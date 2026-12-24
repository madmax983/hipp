//! `cargo xtask <task>`: every CI job of hipp, runnable locally.
//!
//! Each GitHub Actions job installs the toolchain, restores caches and
//! runs one of these tasks, so a task does the same on a laptop as in CI
//! (ADR 0009). `cargo xtask --help` lists them.

mod bench;
mod capi;
mod coverage;
mod examples;
mod flip;
mod gates;
mod oracle;
mod size;
mod util;

use std::path::PathBuf;
use std::process::ExitCode;

use smop::cli::{Parser, Subcommand, clap};
use smop::{Result, sh};

#[derive(Parser)]
#[command(name = "cargo xtask", about = "hipp's CI and developer tasks")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Every gate in CI order: fmt, clippy, feature matrix, examples,
    /// tests, `no_std` targets, size ratchets.
    Ci {
        /// Skip the workspace test suites.
        #[arg(long)]
        quick: bool,
    },
    /// `cargo fmt --all --check` (or format, with --fix).
    Fmt {
        /// Format the code instead of checking it.
        #[arg(long)]
        fix: bool,
    },
    /// clippy on every target, default and all features, `-D warnings`.
    Clippy,
    /// Every line of ci/feature-sets.txt is warning-free, and the lib
    /// unit tests pass in each profile.
    Features,
    /// `cargo test --workspace` against the pinned SQLite oracle.
    Test {
        /// With the hidden `vm` feature (ADR 0005 Stage 2).
        #[arg(long)]
        vm: bool,
    },
    /// Every example in every profile it belongs to.
    Examples {
        /// tiny, full, max, xl, default, runtimes (all when empty).
        profiles: Vec<String>,
    },
    /// The library builds for the `no_std` targets in every profile.
    NoStd {
        /// A target to build (repeatable; all four when absent, skipping
        /// ones that are not installed).
        #[arg(long = "target")]
        targets: Vec<String>,
    },
    /// Build each profile's thumbv7em demo and hold it to its ratchet.
    Size {
        /// tiny, full, max, xl (all when empty).
        profiles: Vec<String>,
        /// Print the measurement without checking it.
        #[arg(long)]
        report_only: bool,
    },
    /// Measure one ELF against a ratchet section (no build).
    SizeGate {
        /// The ELF file.
        elf: PathBuf,
        /// The ci/size-ratchet.toml section.
        #[arg(long, default_value = "tiny")]
        section: String,
        /// Print the measurement without checking it.
        #[arg(long)]
        report_only: bool,
    },
    /// miri over the arena's unsafe and an end-to-end engine run
    /// (nightly with miri and rust-src).
    Miri,
    /// Line coverage of src/ under the workspace tests (llvm-tools).
    Coverage {
        /// Fail below this line-coverage percentage.
        #[arg(long)]
        fail_under: Option<f64>,
    },
    /// Compare the C interface (hipp-capi) with SQLite 3.54.1's: the
    /// same C programs, linked to each, print the same.
    Capi {
        /// Build it for release and install it here as libsqlite3
        /// instead (lib/, include/).
        #[arg(long, value_name = "PREFIX")]
        install: Option<PathBuf>,
    },
    /// Build the pinned SQLite 3.54.1 oracle (SHA3-verified).
    Oracle {
        /// Output directory (default ../hipp-design/oracle).
        dir: Option<PathBuf>,
        /// Print the version of the oracle the tests use, and build
        /// nothing.
        #[arg(long, conflicts_with = "dir")]
        version: bool,
    },
    /// The ADR 0005 flip probe: profile sizes with the VM as the only
    /// SELECT path (build-only).
    FlipProbe {
        /// The Stage 3 probe; optionally only these categories
        /// (readers, triggers, fk, writes, comma-separated).
        #[arg(long, num_args = 0..=1, default_missing_value = "", require_equals = true)]
        s3: Option<String>,
        /// full, max, xl (all three when empty).
        profiles: Vec<String>,
    },
    /// hipp vs SQLite benchmarks (bench/).
    Bench {
        #[command(subcommand)]
        mode: BenchMode,
    },
}

#[derive(Subcommand)]
enum BenchMode {
    /// Lint, check both engines agree, run every benchmark once.
    Smoke,
    /// The full timed run, then the report.
    Full,
    /// The markdown report of an earlier run.
    Report {
        /// Criterion's output directory (default bench/target/criterion).
        dir: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::from(sh::exit_code(&err).unwrap_or(1))
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let root = util::root()?;
    match cli.task {
        Task::Ci { quick } => ci(&root, quick),
        Task::Fmt { fix } => gates::fmt(&root, fix),
        Task::Clippy => gates::clippy(&root),
        Task::Features => gates::features(&root),
        Task::Test { vm } => gates::test(&root, vm),
        Task::Examples { profiles } => examples::run(&root, &profiles),
        Task::NoStd { targets } => gates::no_std(&root, &targets),
        Task::Size {
            profiles,
            report_only,
        } => size::run(&root, &profiles, report_only),
        Task::SizeGate {
            elf,
            section,
            report_only,
        } => size::gate(&root, &elf, &section, report_only),
        Task::Miri => gates::miri(&root),
        Task::Coverage { fail_under } => coverage::run(&root, fail_under),
        Task::Capi {
            install: Some(prefix),
        } => capi::install(&root, &prefix, true),
        Task::Capi { install: None } => capi::check(&root),
        Task::Oracle { version: true, .. } => oracle::version(&root),
        Task::Oracle { dir, .. } => oracle::build(&root, dir.as_deref()).map(|_| ()),
        Task::FlipProbe { s3, profiles } => flip::run(&root, s3.as_deref(), &profiles),
        Task::Bench { mode } => match mode {
            BenchMode::Smoke => bench::smoke(&root),
            BenchMode::Full => bench::full(&root),
            BenchMode::Report { dir } => {
                let dir = dir.unwrap_or_else(|| bench::default_dir(&root));
                println!("{}", bench::report(&dir)?);
                Ok(())
            }
        },
    }
}

/// The CI gates in CI order (`--quick` skips the test suites).
fn ci(root: &std::path::Path, quick: bool) -> Result<()> {
    gates::fmt(root, false)?;
    gates::clippy(root)?;
    gates::features(root)?;
    examples::run(root, &[])?;
    if !quick {
        gates::test(root, false)?;
        gates::test(root, true)?;
        capi::check(root)?;
    }
    gates::no_std(root, &[])?;
    size::run(root, &[], false)?;
    println!("\n==> all gates passed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smop::cli::clap::CommandFactory;

    #[test]
    fn the_cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn flip_probe_s3_forms() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).expect("parses");
            match cli.task {
                Task::FlipProbe { s3, profiles } => (s3, profiles),
                _ => unreachable!("not flip-probe"),
            }
        };
        assert_eq!(parse(&["x", "flip-probe"]), (None, vec![]));
        assert_eq!(
            parse(&["x", "flip-probe", "--s3", "full"]),
            (Some(String::new()), vec!["full".to_owned()])
        );
        assert_eq!(
            parse(&["x", "flip-probe", "--s3=fk,writes"]),
            (Some("fk,writes".to_owned()), vec![])
        );
    }
}
