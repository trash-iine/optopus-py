# optopus

[![CI](https://github.com/trash-iine/optopus-py/actions/workflows/ci.yml/badge.svg)](https://github.com/trash-iine/optopus-py/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Python bindings for [optopus](https://github.com/trash-iine/optopus), a metaheuristic
optimization library for combinatorial problems written in Rust.

## Features

**Problem types**

- `MaxCut` — maximum cut on a weighted graph
- `Qubo` — quadratic unconstrained binary optimization
- `Sat` — boolean satisfiability (MaxSAT-style objective)
- `VertexCover` — minimum vertex cover
- `Tsp` — traveling salesperson, from 2D coordinates, a distance matrix, or a TSPLIB file
- `JobShopScheduling` — job shop scheduling
- `FlowShop` — permutation flow shop scheduling, from processing times or a Taillard file
- `Vrp` — capacitated vehicle routing, from coordinates, a distance matrix, or a CVRPLIB file,
  and a mixed fleet of `VehicleType`s with service times and route-time limits, from
  `Vrp.with_fleet` or a TOML file
- `Qap` — quadratic assignment, from flow and distance matrices or a QAPLIB file
- `BinPacking` — one-dimensional bin packing, from item sizes or an instance file
- `GraphColoring` — minimum proper coloring
- `Formula` — custom objectives over bounded integer variables (binary by default)

Problems over a graph (`MaxCut`, `VertexCover`, `GraphColoring`) can also be built from a
`Graph`, which comes with Erdős-Rényi, Barabási-Albert and Watts-Strogatz random generators
plus 2D/3D periodic lattices.

`PlantedMaxCut` generates Max Cut instances whose optimum is exact by construction, and
`MaxCutKernel` shrinks an instance by exact kernelization — the kernel is an ordinary `MaxCut`,
so any heuristic runs on it and `lift` maps the answer back.

**Generic heuristics** — work with every problem type, neighborhood chosen via `neighbor`:

- `LocalSearch`
- `SimulatedAnnealing`
- `BangBangSimulatedAnnealing`
- `TabuSearch`
- `LateAcceptanceHillClimbing`
- `RandomWalk`
- `BeamSearch`
- `PopulationAnnealing` — replica population along an annealing schedule
- `ParallelTempering` — replicas on a fixed temperature ladder that trade places
- `ReinforcementLearningSearch` — a softmax policy over move features, learned online

**Composed heuristics** — built from other heuristic instances, for every problem:

- `VariableNeighborhoodSearch` — alternates a search heuristic with increasingly disruptive shakes
- `Sequential`, `Iterated`, `Restart` — run steps in turn, iterated local search, restarts
- `GeneticAlgorithm` — steady-state GA over the problem's crossover, with a mutation heuristic
- `BreakoutLocalSearch.from_parts` — breakout local search from a descent and perturbations

**Exact search** — proves the best solution optimal, with another heuristic searching each node:

- `BranchAndBound` — branch-and-bound with a built-in or Python-written bound (`MaxCut`, `Qubo`,
  `Sat`, `VertexCover`, `Formula`)

**Problem-specific heuristics** — exploit one problem's structure, no `neighbor` argument:

- `WalkSat` — WalkSAT/SKC with optional adaptive noise (`Sat`)
- `BreakoutLocalSearch` — tabu descent with adaptive perturbations (`MaxCut`)
- `LinKernighanHelsgaun` — variable-depth edge exchange (`Tsp`)
- `AdaptiveLargeNeighborhoodSearch` — ruin-and-recreate with adaptive operator weights
  (`Vrp`, `Tsp`, `FlowShop`, `BinPacking`, and Python problems with the ruin methods)
- `HybridGeneticSearch` — Vidal's genetic search over giant tours (`Vrp`)
- `IteratedGreedy` — destruction and greedy reconstruction with an insertion descent
  (`FlowShop`)
- `GreedyRandomizedConstruction` — GRASP's randomized greedy construction, one solution per
  call, to use as the perturbation of `Iterated` (`Tsp`, `Vrp`, `FlowShop`, `BinPacking`, and
  Python problems with the ruin methods)

The generic and composed heuristics also accept problems written in Python, see
[Problems written in Python](docs/source/python_problems.md).

Every heuristic takes a `StopCondition` (`max_iteration`, `max_duration_secs`,
`max_failed_update`) and supports reproducible multi-run experiments: `run(problem, runs=N,
seed=...)` returns a `RunReport` with the best objective, per-run `RunResult`s, and timing
statistics.

## Installation

### Prebuilt wheels (no Rust required)

Wheels are attached to each [GitHub release](https://github.com/trash-iine/optopus-py/releases).
Install the one matching your platform:

```bash
# Linux x86_64
pip install https://github.com/trash-iine/optopus-py/releases/download/v0.1.0/optopus-0.1.0-cp39-abi3-manylinux_2_17_x86_64.manylinux2014_x86_64.whl

# macOS (Apple Silicon)
pip install https://github.com/trash-iine/optopus-py/releases/download/v0.1.0/optopus-0.1.0-cp39-abi3-macosx_11_0_arm64.whl

# macOS (Intel)
pip install https://github.com/trash-iine/optopus-py/releases/download/v0.1.0/optopus-0.1.0-cp39-abi3-macosx_11_0_x86_64.whl
```

For another version, replace `v0.1.0` and the version in the filename with the tag you want.
The extension targets the stable ABI (abi3), so a single wheel per platform covers
CPython 3.10+ — no need to match your Python minor version.

### Build from source

For platforms without a prebuilt wheel (Windows, aarch64 Linux, musl), install from the
repository:

```bash
pip install git+https://github.com/trash-iine/optopus-py.git
```

To pin a specific tag or commit:

```bash
pip install git+https://github.com/trash-iine/optopus-py.git@v0.1.0
```

This path compiles the extension, so a [Rust toolchain](https://rustup.rs) (rustc >= 1.88)
is required in addition to Python >= 3.10. pip fetches the vendored `optopus` submodule
automatically — no extra steps needed.

## Quickstart

Max Cut with local search:

```python
import optopus

# Build the graph from a weighted edge list (0-indexed vertices).
mc = optopus.MaxCut.from_edges([
    (0, 1, 1.0),
    (1, 2, 2.0),
    (0, 2, 3.0),
])

# Configure a heuristic and a stopping criterion.
ls = optopus.LocalSearch(
    neighbor="Flip",
    stop=optopus.StopCondition(max_iteration=10_000),
)

# Run it 5 times with a fixed seed for reproducibility.
report = ls.run(mc, runs=5, seed=42)

print(report.best_objective)    # 5.0  (cut edges (0,2)=3 and (1,2)=2)
print(report.runs[0].solution)  # [True, True, False] — side of each vertex
```

QUBO with simulated annealing:

```python
import optopus

# Minimize: -x0 - x1 + 2*x0*x1
q = optopus.Qubo.from_entries([
    (0, 0, -1),
    (0, 1, 2),
    (1, 1, -1),
])

sa = optopus.SimulatedAnnealing(
    neighbor="Flip",
    initial_temperature=10.0,
    cooling_rate=0.99,
    stop=optopus.StopCondition(max_duration_secs=0.2),
)

report = sa.run(q, runs=3, seed=7)

print(report.best_objective)    # -1.0
print(report.runs[0].solution)  # [True, False] — value of each variable
```

See the [documentation](https://trash-iine.github.io/optopus-py/) for the full API reference
and more examples ([日本語版](https://trash-iine.github.io/optopus-py/ja/)). Its sources live
under [`docs/`](docs/source/index.md).

## Development

The Rust core is vendored as a git submodule, so clone with:

```bash
git clone --recurse-submodules https://github.com/trash-iine/optopus-py.git
```

Then:

```bash
uv sync --dev                   # set up the dev environment
uv run pre-commit install       # format and lint on every commit
uv run maturin develop          # build and install the extension into .venv
uv run maturin develop --release  # the same, optimized as the wheels are; use it to time anything
uv run --no-sync pytest         # run the tests against that build
uv run invoke ci                # run every CI check and summarize the results
uv run invoke docs              # build the Sphinx docs
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the development rules.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. The vendored Rust core
[`optopus`](https://github.com/trash-iine/optopus) (under `vendor/optopus`) is licensed
under the same terms.
