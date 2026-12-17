//! Problems written in Python.
//!
//! Any Python object that follows the protocol below can be handed to the
//! generic heuristics. The Rust side wraps it in [`PyProblem`], its solutions
//! in [`PySolution`] and its moves in [`PyMove`], and implements the optopus
//! traits for those wrappers, so the heuristics run unchanged.
//!
//! The problem object provides
//!
//! - `minimize` (bool), the direction of `objective`,
//! - `new_solution(rng)`, a random starting solution,
//! - `objective(solution)`, a float,
//! - `neighborhoods`, a mapping from a name to a neighborhood object.
//!
//! A neighborhood object provides
//!
//! - `neighbors(problem, solution)`, an iterable of moves,
//! - `apply(problem, solution, move)`, the new solution (the old one is left as is),
//! - optionally `delta(problem, solution, move)`, `objective` after minus before,
//! - optionally `random_neighbor(problem, solution, rng)`, one move or `None`,
//! - optionally `tabu_keys(problem, move)`, needed by `TabuSearch`.
//!
//! Heuristics that need more than moves ask for more.
//!
//! - `GeneticAlgorithm` needs `crossover(a, b, rng)` on the problem, the child
//!   of two solutions.
//! - `BreakoutLocalSearch` and `GeneticAlgorithm` compare solutions through an
//!   optional `distance(a, b)` on the problem, a non-negative int, and fall back
//!   to `0` for `a == b` and `1` otherwise.
//! - `AdaptiveLargeNeighborhoodSearch` needs the ruin methods, see
//!   [`RUIN_METHODS`].
//! - `GeneticAlgorithm(crossover="SubProblem")` needs
//!   `extract_sub_problem(a, b)`, a Python problem over what the parents
//!   disagree on, and `lift_solution(a, b, sub_solution)`, the full child.
//! - `BranchAndBound` needs the branching methods, see [`BRANCH_METHODS`].
//!
//! Solutions and moves are opaque to the Rust side. `rng` is a
//! `random.Random` seeded from the run's seed, so a seeded run reproduces.
//!
//! A Python exception inside any of these calls, or a pending signal such as
//! Ctrl-C, stops the run at the next step, and the exception is raised from
//! `run` once the heuristic has returned.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use optopus::building_blocks::representation::{IntVar, IntVars};
use optopus::building_blocks::search::{TabuKey, TabuMemory};
use optopus::error::OptError;
use optopus::prelude::{
    EnabledTabu, Evaluable, Evaluate, Heuristic, MoveToNeighbor, ProblemTrait, SearchState,
    StopCondition,
};
use optopus::trait_defs::{
    Branchable, Crossover, Distance, IntAssignment, RankKeys, Rankable, SubProblemExtractable,
    is_better_after_move, is_better_by_objective,
};
use optopus::trait_defs::{LocalRepair, Ruinable};
use pyo3::call::PyCallArgs;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyMapping, PyTuple};
use rand::Rng;
use rand::rngs::SmallRng;

/// The most neighborhoods one Python problem can declare. Each one is a
/// separate monomorphization of [`PyMove`], so this bounds the code size.
pub const MAX_NEIGHBORHOODS: usize = 8;

/// A neighborhood of a Python problem, with its optional methods looked up once.
struct Neighborhood {
    name: String,
    obj: Py<PyAny>,
    has_delta: bool,
    has_random_neighbor: bool,
    has_tabu_keys: bool,
}

/// The methods `AdaptiveLargeNeighborhoodSearch` needs on a Python problem,
/// one for each required method of [`Ruinable`]. Elements are ints, and a
/// partial is any Python object the methods agree on.
///
/// - `to_partial(solution)`, a fresh mutable copy the others edit in place,
/// - `finish(partial)`, the solution it describes,
/// - `elements(partial)`, the placed elements,
/// - `remove_all(partial, elements)`,
/// - `removal_gain(partial, element)`, what taking it out saves,
/// - `relatedness(a, b)`, smaller is more alike,
/// - `num_buckets(partial)`, the containers an element may go into,
/// - `num_places(partial, bucket)`, the positions a container offers,
/// - `insertion_cost(partial, bucket, place, element)`,
/// - `insert(partial, bucket, place, element)`.
///
/// Optional are `partial_objective(partial)`, the objective without calling
/// `finish`, and `repair_around(partial, anchors, rng)`, a local search around
/// the elements just re-inserted.
pub const RUIN_METHODS: [&str; 10] = [
    "to_partial",
    "finish",
    "elements",
    "remove_all",
    "removal_gain",
    "relatedness",
    "num_buckets",
    "num_places",
    "insertion_cost",
    "insert",
];

/// The methods `BranchAndBound` needs on a Python problem, whose solutions
/// then assign an integer to each variable.
///
/// - `variable_bounds()`, the inclusive `(lower, upper)` range of each variable,
/// - `variable_values(solution)`, the value of each variable in `solution`,
/// - `solution_from_values(values)`, the solution assigning `values`,
/// - `restricted(bounds)`, the same problem with each variable's range
///   narrowed to `bounds`, declaring the same neighborhoods in the same order.
///
/// The objective must not depend on the ranges, since a node's solutions are
/// compared with the whole problem's.
pub const BRANCH_METHODS: [&str; 4] = [
    "variable_bounds",
    "variable_values",
    "solution_from_values",
    "restricted",
];

/// What every solution of one problem needs to read, shared rather than copied.
struct Shared {
    obj: Py<PyAny>,
    minimize: bool,
    has_distance: bool,
    /// The first Python exception raised during the current run. A sub-problem
    /// a crossover cuts out shares its problem's, so an exception raised while
    /// the sub-problem is searched stops the run that holds both.
    error: Arc<Mutex<Option<PyErr>>>,
}

impl Shared {
    /// Runs `f`, recording its exception and returning `None` in its place.
    fn call<T>(&self, f: impl FnOnce(Python<'_>) -> PyResult<T>) -> Option<T> {
        if self.failed() {
            return None;
        }
        Python::attach(f).map_err(|e| self.record(e)).ok()
    }

    fn failed(&self) -> bool {
        self.error.lock().unwrap().is_some()
    }

    /// Keeps the first exception of a run and drops later ones, which are
    /// usually consequences of it.
    fn record(&self, err: PyErr) {
        self.error.lock().unwrap().get_or_insert(err);
    }
}

/// A problem implemented in Python.
pub struct PyProblem {
    shared: Arc<Shared>,
    neighborhoods: Vec<Neighborhood>,
    has_crossover: bool,
    has_partial_objective: bool,
    has_repair_around: bool,
    /// The `random.Random` handed to the Python callbacks, reseeded from the
    /// run's RNG every time a run draws its initial solution.
    rng: Mutex<Option<Py<PyAny>>>,
    /// Whether moves read their `tabu_keys` when priced. Only a tabu search
    /// needs them, so the other heuristics skip the extra Python call.
    record_tabu: AtomicBool,
    /// The range of each variable, read by [`check_branchable`](Self::check_branchable) or
    /// given to a node of a branch-and-bound search.
    domains: OnceLock<IntVars>,
}

impl PyProblem {
    /// Checks `obj` against the protocol and reads its neighborhoods.
    pub fn from_py(obj: &Bound<'_, PyAny>) -> PyResult<Self> {
        Self::reporting_to(obj, Arc::default())
    }

    /// As [`from_py`](Self::from_py), recording exceptions in `error`.
    fn reporting_to(obj: &Bound<'_, PyAny>, error: Arc<Mutex<Option<PyErr>>>) -> PyResult<Self> {
        for method in ["new_solution", "objective"] {
            if !obj.hasattr(method)? {
                return Err(PyTypeError::new_err(format!(
                    "a Python problem needs a '{method}' method"
                )));
            }
        }
        let minimize: bool = obj
            .getattr("minimize")
            .map_err(|_| PyTypeError::new_err("a Python problem needs a 'minimize' attribute"))?
            .extract()?;
        let mapping = obj.getattr("neighborhoods").map_err(|_| {
            PyTypeError::new_err("a Python problem needs a 'neighborhoods' mapping")
        })?;
        let mapping = mapping.cast::<PyMapping>().map_err(|_| {
            PyTypeError::new_err("'neighborhoods' must be a mapping from name to neighborhood")
        })?;

        let mut neighborhoods = Vec::new();
        for item in mapping.items()?.iter() {
            let (name, nb): (String, Bound<'_, PyAny>) = item.extract()?;
            for method in ["neighbors", "apply"] {
                if !nb.hasattr(method)? {
                    return Err(PyTypeError::new_err(format!(
                        "neighborhood '{name}' needs a '{method}' method"
                    )));
                }
            }
            neighborhoods.push(Neighborhood {
                has_delta: nb.hasattr("delta")?,
                has_random_neighbor: nb.hasattr("random_neighbor")?,
                has_tabu_keys: nb.hasattr("tabu_keys")?,
                obj: nb.unbind(),
                name,
            });
        }
        if neighborhoods.is_empty() {
            return Err(PyValueError::new_err("'neighborhoods' must not be empty"));
        }
        if neighborhoods.len() > MAX_NEIGHBORHOODS {
            return Err(PyValueError::new_err(format!(
                "a Python problem can declare at most {MAX_NEIGHBORHOODS} neighborhoods"
            )));
        }

        Ok(Self {
            shared: Arc::new(Shared {
                obj: obj.clone().unbind(),
                minimize,
                has_distance: obj.hasattr("distance")?,
                error,
            }),
            neighborhoods,
            has_crossover: obj.hasattr("crossover")?,
            has_partial_objective: obj.hasattr("partial_objective")?,
            has_repair_around: obj.hasattr("repair_around")?,
            rng: Mutex::new(None),
            record_tabu: AtomicBool::new(false),
            domains: OnceLock::new(),
        })
    }

    pub fn minimize(&self) -> bool {
        self.shared.minimize
    }

    /// Fails unless the problem has every method in [`RUIN_METHODS`], naming `heuristic` as
    /// the one that needs them.
    pub fn check_ruinable(&self, heuristic: &str) -> Result<(), String> {
        let missing: Vec<_> = Python::attach(|py| {
            let obj = self.shared.obj.bind(py);
            RUIN_METHODS
                .iter()
                .filter(|m| !obj.hasattr(**m).unwrap_or(false))
                .map(|m| format!("'{m}'"))
                .collect()
        });
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{heuristic} needs these methods on the problem: {}",
                missing.join(", ")
            ))
        }
    }

    /// The index of the neighborhood called `name`, for picking the [`PyMove`] type.
    pub fn neighborhood_index(&self, name: &str) -> Result<usize, String> {
        self.neighborhoods
            .iter()
            .position(|nb| nb.name == name)
            .ok_or_else(|| {
                let valid: Vec<_> = self
                    .neighborhoods
                    .iter()
                    .map(|nb| nb.name.as_str())
                    .collect();
                format!(
                    "invalid neighbor '{name}' for this problem (use {})",
                    valid.join(", ")
                )
            })
    }

    /// Makes the moves of every neighborhood carry their tabu keys, or fails
    /// when the neighborhood at `k` has no `tabu_keys`.
    pub fn enable_tabu(&self, k: usize) -> Result<(), String> {
        let nb = &self.neighborhoods[k];
        if nb.has_tabu_keys {
            self.record_tabu.store(true, Ordering::Relaxed);
            Ok(())
        } else {
            Err(format!(
                "TabuSearch needs a 'tabu_keys' method on neighborhood '{}'",
                nb.name
            ))
        }
    }

    /// Fails unless the problem can cut out and lift back a sub-problem, for
    /// `GeneticAlgorithm`'s `"SubProblem"` crossover.
    pub fn check_sub_problem(&self) -> Result<(), String> {
        let missing: Vec<_> = Python::attach(|py| {
            let obj = self.shared.obj.bind(py);
            ["extract_sub_problem", "lift_solution"]
                .into_iter()
                .filter(|m| !obj.hasattr(*m).unwrap_or(false))
                .map(|m| format!("'{m}'"))
                .collect()
        });
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "crossover 'SubProblem' needs these methods on the problem: {}",
                missing.join(", ")
            ))
        }
    }

    /// Fails unless the problem has every method in [`BRANCH_METHODS`] and its
    /// `variable_bounds` are valid ranges, which it keeps for the search.
    pub fn check_branchable(&self) -> Result<(), String> {
        let missing: Vec<_> = Python::attach(|py| {
            let obj = self.shared.obj.bind(py);
            BRANCH_METHODS
                .iter()
                .filter(|m| !obj.hasattr(**m).unwrap_or(false))
                .map(|m| format!("'{m}'"))
                .collect()
        });
        if !missing.is_empty() {
            return Err(format!(
                "BranchAndBound needs these methods on the problem: {}",
                missing.join(", ")
            ));
        }
        if self.domains.get().is_some() {
            return Ok(());
        }
        let bounds: Vec<(i64, i64)> = Python::attach(|py| {
            self.shared
                .obj
                .bind(py)
                .call_method0("variable_bounds")?
                .extract()
        })
        .map_err(|e| format!("variable_bounds() must return a list of (lower, upper) ints: {e}"))?;
        let vars = int_vars(&bounds)?;
        let _ = self.domains.set(vars);
        Ok(())
    }

    /// The sub-problem `obj` describes, checked to declare this problem's
    /// neighborhoods in the same order, since a heuristic picks its move by
    /// position.
    fn sub_problem(&self, obj: &Bound<'_, PyAny>) -> PyResult<Self> {
        let sub = Self::reporting_to(obj, Arc::clone(&self.shared.error))?;
        let names = |p: &Self| -> Vec<String> {
            p.neighborhoods.iter().map(|nb| nb.name.clone()).collect()
        };
        if names(&sub) != names(self) {
            return Err(PyValueError::new_err(format!(
                "extract_sub_problem must return a problem with the neighborhoods {:?} in that \
                 order, got {:?}",
                names(self),
                names(&sub)
            )));
        }
        sub.record_tabu
            .store(self.record_tabu.load(Ordering::Relaxed), Ordering::Relaxed);
        // A branch-and-bound node is searched from the solution it is warm-started with, so
        // `new_solution` never seeds its rng: it draws from the problem's.
        if let Some(rng) = self.rng.lock().unwrap().as_ref() {
            *sub.rng.lock().unwrap() = Some(rng.clone_ref(obj.py()));
        }
        Ok(sub)
    }

    /// A problem that stands in for a sub-problem `extract_sub_problem` failed
    /// to return. It shares this problem's failed state, so the search on it
    /// stops before its first step.
    fn stand_in(&self) -> Self {
        Python::attach(|py| Self {
            shared: Arc::clone(&self.shared),
            neighborhoods: self
                .neighborhoods
                .iter()
                .map(|nb| Neighborhood {
                    name: nb.name.clone(),
                    obj: nb.obj.clone_ref(py),
                    has_delta: nb.has_delta,
                    has_random_neighbor: nb.has_random_neighbor,
                    has_tabu_keys: nb.has_tabu_keys,
                })
                .collect(),
            has_crossover: self.has_crossover,
            has_partial_objective: self.has_partial_objective,
            has_repair_around: self.has_repair_around,
            rng: Mutex::new(None),
            record_tabu: AtomicBool::new(self.record_tabu.load(Ordering::Relaxed)),
            domains: OnceLock::new(),
        })
    }

    /// Takes the exception the last run stopped on, if any.
    pub fn take_error(&self) -> Option<PyErr> {
        self.shared.error.lock().unwrap().take()
    }

    /// Runs `f`, recording its exception and returning `None` in its place.
    fn call<T>(&self, f: impl FnOnce(Python<'_>) -> PyResult<T>) -> Option<T> {
        self.shared.call(f)
    }

    /// Calls the problem's method `name`, with `fallback` in place of a result
    /// once a callback has raised.
    fn call_method<T: for<'a, 'py> FromPyObject<'a, 'py>>(
        &self,
        name: &str,
        args: impl for<'py> PyCallArgs<'py>,
        fallback: T,
    ) -> T {
        self.call(|py| {
            self.shared
                .obj
                .bind(py)
                .call_method1(name, args)?
                .extract()
                .map_err(Into::into)
        })
        .unwrap_or(fallback)
    }

    /// A solution that stands in for one a failed callback did not return.
    /// The run stops before it looks at it, see [`Guarded`].
    fn placeholder(&self) -> PySolution {
        PySolution {
            value: Python::attach(|py| py.None()),
            objective: f64::NAN,
            shared: self.shared.clone(),
            values: Arc::default(),
        }
    }

    fn py_rng<'py>(&self, py: Python<'py>) -> Bound<'py, PyAny> {
        self.rng
            .lock()
            .unwrap()
            .as_ref()
            .expect("new_solution seeds the rng before any move is drawn")
            .bind(py)
            .clone()
    }

    /// Draws the seed of the `random.Random` the callbacks get from the run's RNG, as drawing
    /// the initial solution does first.
    fn seed_callbacks<'py>(
        &self,
        py: Python<'py>,
        rng: &mut impl Rng,
    ) -> PyResult<Bound<'py, PyAny>> {
        let seed: u64 = rng.random();
        let py_rng = py.import("random")?.getattr("Random")?.call1((seed,))?;
        *self.rng.lock().unwrap() = Some(py_rng.clone().unbind());
        Ok(py_rng)
    }

    /// Prepares a run that starts from a given solution instead of `new_solution`: the
    /// callbacks' `random.Random` is seeded from the run's RNG all the same.
    pub fn start_from_given(&self, rng: &mut impl Rng) {
        self.call(|py| self.seed_callbacks(py, rng).map(drop));
    }

    /// `value`, an `initial_solution` from Python, as a solution with its objective.
    pub fn given_solution(&self, value: &Bound<'_, PyAny>) -> PyResult<PySolution> {
        self.solution(value.py(), value.clone())
    }

    fn objective(&self, py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<f64> {
        self.shared
            .obj
            .bind(py)
            .call_method1(intern!(py, "objective"), (value,))?
            .extract()
    }

    fn solution(&self, py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<PySolution> {
        Ok(PySolution {
            objective: self.objective(py, &value)?,
            value: value.unbind(),
            shared: self.shared.clone(),
            values: Arc::default(),
        })
    }
}

/// A solution of a [`PyProblem`], with its objective cached.
pub struct PySolution {
    pub value: Py<PyAny>,
    pub objective: f64,
    shared: Arc<Shared>,
    /// The value of each variable, read from `variable_values` the first time a
    /// branch-and-bound search asks, and shared by the clones.
    values: Arc<OnceLock<Vec<i64>>>,
}

impl Clone for PySolution {
    /// Solutions are never mutated in place (`apply` returns a new one), so a
    /// clone shares the Python object.
    fn clone(&self) -> Self {
        Self {
            value: Python::attach(|py| self.value.clone_ref(py)),
            objective: self.objective,
            shared: self.shared.clone(),
            values: Arc::clone(&self.values),
        }
    }
}

impl Evaluate for PySolution {
    fn evaluate(&self) -> Evaluable<f64> {
        evaluable(self.shared.minimize, self.objective)
    }
}

/// A Python problem has one objective, so its solutions rank by it.
impl Rankable for PySolution {
    fn is_better_than(&self, other: &Self) -> bool {
        is_better_by_objective(self, other)
    }
}

impl RankKeys<1> for PySolution {
    fn rank_keys(&self) -> [f64; 1] {
        [self.evaluate().minimized()]
    }
}

impl Distance for PySolution {
    fn distance(&self, other: &Self) -> usize {
        self.shared
            .call(|py| {
                let (a, b) = (self.value.bind(py), other.value.bind(py));
                if self.shared.has_distance {
                    self.shared
                        .obj
                        .bind(py)
                        .call_method1("distance", (a, b))?
                        .extract()
                } else {
                    Ok(usize::from(!a.eq(b)?))
                }
            })
            .unwrap_or(0)
    }
}

fn evaluable(minimize: bool, value: f64) -> Evaluable<f64> {
    if minimize {
        Evaluable::Minimize(value)
    } else {
        Evaluable::Maximize(value)
    }
}

impl ProblemTrait for PyProblem {
    type Solution = PySolution;

    fn new_solution(&self, rng: &mut impl Rng) -> PySolution {
        let made = self.call(|py| {
            let py_rng = self.seed_callbacks(py, rng)?;
            let value = self
                .shared
                .obj
                .bind(py)
                .call_method1("new_solution", (py_rng,))?;
            self.solution(py, value)
        });
        made.unwrap_or_else(|| self.placeholder())
    }
}

/// A move in the neighborhood at index `K` of a [`PyProblem`], with its delta.
pub struct PyMove<const K: usize> {
    mv: Py<PyAny>,
    delta: f64,
    minimize: bool,
    /// Empty unless a tabu search is running, see [`PyProblem::enable_tabu`].
    tabu_keys: Vec<TabuKey>,
}

impl<const K: usize> Clone for PyMove<K> {
    fn clone(&self) -> Self {
        Self {
            mv: Python::attach(|py| self.mv.clone_ref(py)),
            delta: self.delta,
            minimize: self.minimize,
            tabu_keys: self.tabu_keys.clone(),
        }
    }
}

impl<const K: usize> Evaluate for PyMove<K> {
    fn evaluate(&self) -> Evaluable<f64> {
        evaluable(self.minimize, self.delta)
    }
}

/// A move ranks by the change it makes to the objective, the one key of a [`PySolution`].
impl<const K: usize> Rankable for PyMove<K> {
    fn is_better_than(&self, other: &Self) -> bool {
        is_better_by_objective(self, other)
    }
}

impl<const K: usize> RankKeys<1> for PyMove<K> {
    fn rank_keys(&self) -> [f64; 1] {
        [self.evaluate().minimized()]
    }
}

impl<const K: usize> PyMove<K> {
    /// Prices `mv` against `sol`, with the neighborhood's `delta` when it has
    /// one and by applying it otherwise.
    fn priced(
        prob: &PyProblem,
        py: Python<'_>,
        sol: &PySolution,
        mv: Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let nb = &prob.neighborhoods[K];
        let problem = prob.shared.obj.bind(py);
        let delta = if nb.has_delta {
            nb.obj
                .bind(py)
                .call_method1(intern!(py, "delta"), (problem, sol.value.bind(py), &mv))?
                .extract()?
        } else {
            let next = nb
                .obj
                .bind(py)
                .call_method1(intern!(py, "apply"), (problem, sol.value.bind(py), &mv))?;
            prob.objective(py, &next)? - sol.objective
        };
        let tabu_keys = if nb.has_tabu_keys && prob.record_tabu.load(Ordering::Relaxed) {
            let keys = nb
                .obj
                .bind(py)
                .call_method1(intern!(py, "tabu_keys"), (problem, &mv))?;
            // One key, or a list of them.
            if keys.cast::<PyList>().is_ok() {
                keys.try_iter()?
                    .map(|k| tabu_key(&k?))
                    .collect::<PyResult<_>>()?
            } else {
                vec![tabu_key(&keys)?]
            }
        } else {
            Vec::new()
        };
        Ok(Self {
            mv: mv.unbind(),
            delta,
            minimize: prob.shared.minimize,
            tabu_keys,
        })
    }
}

/// Reads one tabu key, a non-negative int or a tuple of two or three of them.
fn tabu_key(key: &Bound<'_, PyAny>) -> PyResult<TabuKey> {
    let invalid = || {
        PyTypeError::new_err(
            "tabu_keys must return a non-negative int, a tuple of 2 or 3 of them, or a list of those",
        )
    };
    if let Ok(t) = key.cast::<PyTuple>() {
        let ix: Vec<usize> = t.extract().map_err(|_| invalid())?;
        return match ix[..] {
            [i, j] => Ok(TabuKey::Pair(i, j)),
            [i, j, k] => Ok(TabuKey::Triple(i, j, k)),
            _ => Err(invalid()),
        };
    }
    // An int is whatever the user computed, so it is a `Var`, kept in the map. `DenseVar` would
    // size an array by it, and a key such as `item * 10**15 + bin` aborted the process.
    key.extract::<usize>()
        .map(TabuKey::Var)
        .map_err(|_| invalid())
}

impl<const K: usize> MoveToNeighbor<PyProblem> for PyMove<K> {
    fn apply_to_solution(&self, prob: &PyProblem, sol: &mut PySolution) -> Result<(), OptError> {
        let next = prob.call(|py| {
            let value = prob.neighborhoods[K].obj.bind(py).call_method1(
                intern!(py, "apply"),
                (
                    prob.shared.obj.bind(py),
                    sol.value.bind(py),
                    self.mv.bind(py),
                ),
            )?;
            prob.solution(py, value)
        });
        match next {
            Some(next) => {
                *sol = next;
                Ok(())
            }
            None => Err(OptError::InvalidState(
                "a Python callback raised an exception".to_string(),
            )),
        }
    }

    fn iter(prob: &PyProblem, sol: &PySolution) -> impl Iterator<Item = Self> + Send {
        prob.call(|py| {
            prob.neighborhoods[K]
                .obj
                .bind(py)
                .call_method1(
                    intern!(py, "neighbors"),
                    (prob.shared.obj.bind(py), sol.value.bind(py)),
                )?
                .try_iter()?
                .map(|mv| Self::priced(prob, py, sol, mv?))
                .collect::<PyResult<Vec<_>>>()
        })
        .unwrap_or_default()
        .into_iter()
    }

    fn random_neighbor(prob: &PyProblem, sol: &PySolution, rng: &mut SmallRng) -> Option<Self> {
        let nb = &prob.neighborhoods[K];
        prob.call(|py| {
            let problem = prob.shared.obj.bind(py);
            let value = sol.value.bind(py);
            let mv = if nb.has_random_neighbor {
                let mv = nb.obj.bind(py).call_method1(
                    intern!(py, "random_neighbor"),
                    (problem, value, prob.py_rng(py)),
                )?;
                if mv.is_none() {
                    return Ok(None);
                }
                mv
            } else {
                // Pick before pricing, so only the chosen move pays for its delta.
                let moves: Vec<_> = nb
                    .obj
                    .bind(py)
                    .call_method1(intern!(py, "neighbors"), (problem, value))?
                    .try_iter()?
                    .collect::<PyResult<_>>()?;
                if moves.is_empty() {
                    return Ok(None);
                }
                let i = rng.random_range(0..moves.len());
                moves.into_iter().nth(i).unwrap()
            };
            Self::priced(prob, py, sol, mv).map(Some)
        })
        .flatten()
    }

    fn move_to_be_better_than(
        &self,
        _prob: &PyProblem,
        src: &PySolution,
        other: &PySolution,
    ) -> bool {
        is_better_after_move(self, src, other)
    }

    fn tabu_policy(&self) -> Option<&dyn EnabledTabu> {
        Some(self)
    }
}

impl<const K: usize> EnabledTabu for PyMove<K> {
    /// A move is allowed while none of its keys is tabu.
    fn is_move_enabled(&self, tabu: &TabuMemory, iteration: u64) -> bool {
        self.tabu_keys
            .iter()
            .all(|&k| tabu.is_enabled(k, iteration))
    }

    fn add_to_tabu_map(&self, tabu: &mut TabuMemory, iteration: u64, rng: &mut SmallRng) {
        for &key in &self.tabu_keys {
            tabu.forbid(key, iteration, rng);
        }
    }
}

/// The GA crossover of a [`PyProblem`], its `crossover(a, b, rng)` method.
pub struct PyCrossover;

impl PyCrossover {
    pub fn new(prob: &PyProblem) -> Result<Self, String> {
        if prob.has_crossover {
            Ok(Self)
        } else {
            Err("GeneticAlgorithm needs a 'crossover' method on the problem".to_string())
        }
    }
}

impl PySolution {
    /// The value of each variable, from the problem's `variable_values`, or
    /// an empty list once a callback has raised.
    fn values(&self) -> &[i64] {
        self.values.get_or_init(|| {
            self.shared
                .call(|py| {
                    self.shared
                        .obj
                        .bind(py)
                        .call_method1(intern!(py, "variable_values"), (self.value.bind(py),))?
                        .extract()
                })
                .unwrap_or_default()
        })
    }
}

/// The ranges `bounds` gives, or why they are not ranges.
fn int_vars(bounds: &[(i64, i64)]) -> Result<IntVars, String> {
    bounds
        .iter()
        .enumerate()
        .map(|(i, &(lower, upper))| {
            if lower > upper {
                return Err(format!(
                    "variable {i} has lower bound {lower} above upper bound {upper}"
                ));
            }
            if i128::from(upper) - i128::from(lower) >= i128::from(u64::MAX) {
                return Err(format!("variable {i} ranges over every i64"));
            }
            Ok(IntVar::new(lower, upper))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(IntVars::new)
}

impl IntAssignment for PyProblem {
    fn domains(&self) -> &IntVars {
        self.domains
            .get()
            .expect("check_branchable reads the ranges before a search branches")
    }

    fn get(sol: &PySolution, i: usize) -> i64 {
        sol.values().get(i).copied().unwrap_or(0)
    }

    fn assign(&self, sol: &mut PySolution, i: usize, value: i64) {
        let mut values = sol.values().to_vec();
        if let Some(v) = values.get_mut(i) {
            *v = value;
        }
        *sol = self.solution_with_values(values);
    }
}

impl PyProblem {
    /// The problem's `solution_from_values`, or a placeholder once a callback
    /// has raised.
    fn solution_with_values(&self, values: Vec<i64>) -> PySolution {
        self.call(|py| {
            let value = self
                .shared
                .obj
                .bind(py)
                .call_method1(intern!(py, "solution_from_values"), (values.clone(),))?;
            let sol = self.solution(py, value)?;
            let _ = sol.values.set(values);
            Ok(sol)
        })
        .unwrap_or_else(|| self.placeholder())
    }
}

impl Branchable for PyProblem {
    fn restricted(&self, vars: IntVars) -> Self {
        let bounds: Vec<(i64, i64)> = vars.iter().map(|v| (v.lower(), v.upper())).collect();
        let node = self.call(|py| {
            let obj = self
                .shared
                .obj
                .bind(py)
                .call_method1(intern!(py, "restricted"), (bounds,))?;
            self.sub_problem(&obj)
        });
        let node = node.unwrap_or_else(|| self.stand_in());
        let _ = node.domains.set(vars);
        node
    }

    /// optopus calls this with values inside the ranges and expects a solution
    /// back, so a callback that raises gives a placeholder and stops the run.
    fn solution_from_values(&self, values: Vec<i64>) -> Result<PySolution, OptError> {
        Ok(self.solution_with_values(values))
    }
}

impl SubProblemExtractable for PyProblem {
    fn extract_sub_problem(&self, sol1: &PySolution, sol2: &PySolution) -> Self {
        let sub = self.call(|py| {
            let obj = self.shared.obj.bind(py).call_method1(
                intern!(py, "extract_sub_problem"),
                (sol1.value.bind(py), sol2.value.bind(py)),
            )?;
            self.sub_problem(&obj)
        });
        sub.unwrap_or_else(|| self.stand_in())
    }

    fn lift_solution(
        &self,
        sol1: &PySolution,
        sol2: &PySolution,
        sub_solution: &PySolution,
    ) -> PySolution {
        let lifted = self.call(|py| {
            let value = self.shared.obj.bind(py).call_method1(
                intern!(py, "lift_solution"),
                (
                    sol1.value.bind(py),
                    sol2.value.bind(py),
                    sub_solution.value.bind(py),
                ),
            )?;
            self.solution(py, value)
        });
        lifted.unwrap_or_else(|| self.placeholder())
    }
}

impl Crossover<PyProblem> for PyCrossover {
    fn crossover(
        &mut self,
        prob: &PyProblem,
        sol1: &PySolution,
        sol2: &PySolution,
        _rng: &mut SmallRng,
    ) -> Result<PySolution, OptError> {
        prob.call(|py| {
            let child = prob.shared.obj.bind(py).call_method1(
                "crossover",
                (sol1.value.bind(py), sol2.value.bind(py), prob.py_rng(py)),
            )?;
            prob.solution(py, child)
        })
        .ok_or_else(|| OptError::InvalidState("a Python callback raised an exception".into()))
    }
}

/// Ruin and recreate on a Python problem, through the methods in
/// [`RUIN_METHODS`]. A failed callback records its exception and answers with a
/// harmless value, one container with one place, so the operators finish their
/// iteration and the run stops at the next step.
impl Ruinable for PyProblem {
    type Element = usize;
    type Partial = Py<PyAny>;

    fn to_partial(&self, sol: &PySolution) -> Py<PyAny> {
        self.call(|py| {
            let p = self
                .shared
                .obj
                .bind(py)
                .call_method1("to_partial", (sol.value.bind(py),))?;
            Ok(p.unbind())
        })
        .unwrap_or_else(|| Python::attach(|py| py.None()))
    }

    fn finish(&self, partial: &Py<PyAny>) -> PySolution {
        self.call(|py| {
            let value = self
                .shared
                .obj
                .bind(py)
                .call_method1("finish", (partial.bind(py),))?;
            self.solution(py, value)
        })
        .unwrap_or_else(|| self.placeholder())
    }

    fn elements(&self, partial: &Py<PyAny>, out: &mut Vec<usize>) {
        out.clear();
        if let Some(elements) = self.call(|py| {
            self.shared
                .obj
                .bind(py)
                .call_method1("elements", (partial.bind(py),))?
                .try_iter()?
                .map(|e| e?.extract::<usize>())
                .collect::<PyResult<Vec<_>>>()
        }) {
            out.extend(elements);
        }
    }

    fn remove_all(&self, partial: &mut Py<PyAny>, set: &[usize]) {
        self.call(|py| {
            self.shared
                .obj
                .bind(py)
                .call_method1("remove_all", (partial.bind(py), set))
                .map(drop)
        });
    }

    fn removal_gain(&self, partial: &Py<PyAny>, element: usize) -> f64 {
        self.call_method("removal_gain", (partial, element), 0.0)
    }

    fn relatedness(&self, a: usize, b: usize) -> f64 {
        self.call_method("relatedness", (a, b), 0.0)
    }

    fn num_buckets(&self, partial: &Py<PyAny>) -> usize {
        self.call_method("num_buckets", (partial,), 1)
    }

    fn num_places(&self, partial: &Py<PyAny>, bucket: usize) -> usize {
        self.call_method("num_places", (partial, bucket), 1)
    }

    fn insertion_cost(
        &self,
        partial: &Py<PyAny>,
        bucket: usize,
        place: usize,
        element: usize,
    ) -> f64 {
        self.call_method("insertion_cost", (partial, bucket, place, element), 0.0)
    }

    fn insert(&self, partial: &mut Py<PyAny>, bucket: usize, place: usize, element: usize) {
        self.call(|py| {
            self.shared
                .obj
                .bind(py)
                .call_method1("insert", (partial.bind(py), bucket, place, element))
                .map(drop)
        });
    }

    fn partial_energy(&self, partial: &Py<PyAny>) -> f64 {
        let objective = if self.has_partial_objective {
            self.call_method("partial_objective", (partial,), f64::NAN)
        } else {
            self.finish(partial).objective
        };
        evaluable(self.shared.minimize, objective).minimized()
    }
}

/// The ALNS local repair of a [`PyProblem`], its `repair_around` method.
pub struct PyRepair;

impl PyRepair {
    /// `None` when the problem has no `repair_around`, so ALNS runs plain ruin
    /// and recreate.
    pub fn new(prob: &PyProblem) -> Option<Self> {
        prob.has_repair_around.then_some(Self)
    }
}

impl LocalRepair<PyProblem> for PyRepair {
    fn repair_around(
        &mut self,
        prob: &PyProblem,
        partial: &mut Py<PyAny>,
        anchors: &[usize],
        _rng: &mut SmallRng,
    ) {
        prob.call(|py| {
            prob.shared
                .obj
                .bind(py)
                .call_method1(
                    "repair_around",
                    (partial.bind(py), anchors, prob.py_rng(py)),
                )
                .map(drop)
        });
    }
}

/// Stops a heuristic on a [`PyProblem`] as soon as a Python callback has
/// raised or a signal such as Ctrl-C is pending.
///
/// Every heuristic built for a Python problem is wrapped, nested ones
/// included, so a VNS step stops as promptly as the VNS itself.
pub struct Guarded {
    pub inner: Box<dyn Heuristic<PyProblem>>,
}

impl Heuristic<PyProblem> for Guarded {
    fn clear(&mut self) {
        self.inner.clear();
    }

    fn stop_condition(&self) -> &StopCondition {
        self.inner.stop_condition()
    }

    fn is_done(&self, state: &SearchState<'_, PyProblem>) -> bool {
        let prob = state.instance;
        prob.call(|py| py.check_signals());
        prob.shared.failed() || self.inner.is_done(state)
    }

    fn run_once(&mut self, state: &mut SearchState<'_, PyProblem>) -> Result<(), OptError> {
        self.inner.run_once(state)
    }
}
