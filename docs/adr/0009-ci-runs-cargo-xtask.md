# ADR 0009 — CI runs `cargo xtask`, scripted with smop

- **Status:** accepted (2026-12-11), in v0.17
- **Context:** CI logic lived in three places that drifted: inline bash
  in `.github/workflows/*.yml` (the feature-matrix loop, the size steps,
  the coverage summary), bash scripts in `ci/` (`local-gates.sh`,
  `run-examples.sh`, `build-oracle.sh`, `coverage.sh`, `flip_probe.sh`)
  and Python (`ci/size_gate.py`, `bench/report.py`). `local-gates.sh`
  restated each job by hand, so "passes locally" and "passes in CI" were
  two claims. The scripts needed bash, Python 3.11+ (`tomllib`) and awk,
  and none of them had tests. Mark asked (2026-12-11) for all CI to run
  on a cargo xtask scripted with [smop](https://crates.io/crates/smop),
  a scripting crate built for xtasks (feature-gated modules, `sh::cargo()`
  reuses the running cargo, errors name the failed command and keep its
  exit code).

## Decision

1. **An `xtask` workspace member** (`xtask/`, `publish = false`) holds
   every CI task, reached through the alias in `.cargo/config.toml`:
   `cargo xtask <task>`. It depends on `smop` 0.4 with only the
   features it uses (`sh`, `fs`, `path`, `env`, `cli`, `toml`, `json`).
   The core `hipp` package keeps zero dependencies; the xtask is a
   separate package, as `runtimes/` is.
2. **Each workflow job is a thin wrapper:** check out, install the
   pinned toolchain, restore caches, run one `cargo xtask <task>`.
   Toolchain installation and caching stay in YAML because they must
   exist before cargo can run; nothing else does.

   | CI job | task | replaces |
   |---|---|---|
   | fmt | `cargo xtask fmt` (`--fix` formats) | inline `cargo fmt` |
   | clippy | `cargo xtask clippy` | inline |
   | feature matrix | `cargo xtask features` | inline bash loop |
   | test / test_vm | `cargo xtask oracle`, `cargo xtask test [--vm]` | `ci/build-oracle.sh`, inline |
   | examples | `cargo xtask examples [profile...]` | `ci/run-examples.sh` |
   | no_std | `cargo xtask no-std --target T` | inline |
   | size | `cargo xtask size [profile...]`; `cargo xtask size-gate ELF --section S` measures one file | `ci/size_gate.py`, inline |
   | miri | `cargo xtask miri` | inline |
   | coverage | `cargo xtask coverage --fail-under 80` | `ci/coverage.sh` |
   | bench (PR / dispatch) | `cargo xtask bench smoke` / `full` / `report` | inline, `bench/report.py` |
   | (local) | `cargo xtask ci [--quick]`: the gates in CI order | `ci/local-gates.sh` |
   | (local) | `cargo xtask flip-probe [--s3[=cats]]` | `ci/flip_probe.sh` |

3. **The scripts are deleted, the data stays.** `ci/size-ratchet.toml`
   and `ci/feature-sets.txt` remain the reviewed inputs; the xtask reads
   them. The size gate's ELF reader is plain Rust over the standard
   library, so no task needs Python or binutils.
4. **The tasks are tested.** Unit tests cover the ELF reader (a
   synthetic ELF32), the ratchet verdicts, the feature-set and ratchet
   files as checked in, the example lists, the coverage and criterion
   parsers and the CLI. They run in `cargo test --workspace`, so CI tests
   its own scripting.
5. **CI-only behaviour is explicit.** In CI (`CI` set) `cargo xtask test`
   requires the 3.54.1 pin; locally it skips the one pin-only test with
   a warning, as `local-gates.sh` did. Log groups (`::group::`) and the
   job summary are written only under GitHub Actions.
6. **External tools that remain:** `curl`, `openssl` (SHA3-256), `unzip`
   and a C compiler for the oracle build, and `rustup` for miri's
   nightly. Their checksums and flags are unchanged; the oracle cache key
   hashes `xtask/src/oracle.rs`, so a change there rebuilds it.

## Consequences

- A job's logic changes in one Rust file, reviewed and tested; the YAML
  rarely changes.
- The workspace gains a dev-only package and smop's small dependency
  tree (clap, serde, toml, tempfile, which) in `Cargo.lock`. None of it
  reaches the `hipp` crate or the size-gated builds.
- `cargo test --workspace` and `cargo clippy --workspace` also build the
  xtask (a few seconds).
- Historical records (`STATUS.md`, older ADRs, `docs/HISTORY.md`, past
  CHANGELOG entries) still name the old scripts; the table above maps
  them.
