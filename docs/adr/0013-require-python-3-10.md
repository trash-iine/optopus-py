# 0013. Require CPython 3.10 or later

- Date: 2026-12-17
- Status: Accepted

## Context

The wheel targets the stable ABI from CPython 3.9 (`abi3-py39`), and CI tested 3.9 and 3.13 on
Linux, macOS and Windows. GitHub moved `ubuntu-latest` to Ubuntu 26.04, for which
`actions/setup-python` ships no CPython 3.9: its manifest lists 3.9 up to Ubuntu 24.04 only, and
3.10 onwards for 26.04. The `python (ubuntu-latest, 3.9)` job fails at setup on every pull
request, whatever it changes. CPython 3.9 reached its end of life in October 2025.

## Options considered

- **Pin the 3.9 job to `ubuntu-24.04`.** Keeps the supported range and fixes CI at once, but
  keeps a Python that gets no security fixes and only postpones the problem until 24.04 is
  retired.
- **Raise the minimum to CPython 3.10.** Drops a Python past its end of life and uses the oldest
  one the current runners still ship; users on 3.9 have to stay on a release that supports it.

## Decision

Raise the minimum to CPython 3.10: `requires-python = ">=3.10"`, pyo3's `abi3-py310`, and the CI
matrix tests 3.10 and 3.13. The oldest tested version stays the minimum supported one.

## Consequences

- Wheels from the next release are tagged `cp310-abi3` instead of `cp39-abi3`. `invoke
  set-version` takes the tag from the `abi3-pyXY` feature in `Cargo.toml` and moves the wheel URLs
  in the docs with it, and `invoke check-version` flags a URL whose tag disagrees. Until that
  release the docs keep naming the `cp39` wheels of `v0.1.0`, which are the files that exist.
- Ruff targets 3.10 from `requires-python`, so the code follows its rules for that version, such
  as `zip(..., strict=...)` and `itertools.pairwise`.
- When `ubuntu-latest` or `setup-python` stops shipping the minimum version, raise the minimum the
  same way, in a PR of its own with a new ADR.
