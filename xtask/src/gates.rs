//! The plain cargo gates: fmt, clippy, the feature matrix, the
//! workspace tests, the `no_std` builds and miri.

use std::path::Path;

use smop::{Context, Result, anyhow::bail, fs, sh};

use crate::util::{self, NO_STD_TARGETS, PROFILES, cargo, group};

/// The pin-only test that needs the exact 3.54.1 oracle binary.
const PIN_ONLY_TEST: &str = "literal_bits_match_oracle_on_corpus";

/// `cargo fmt --all` (`--check` unless `fix`).
///
/// # Errors
///
/// When the code is not formatted (or `cargo fmt` fails).
pub fn fmt(root: &Path, fix: bool) -> Result<()> {
    group("fmt", || {
        let mut args = vec!["fmt", "--all"];
        if !fix {
            args.extend(["--", "--check"]);
        }
        cargo(root, args).run()
    })
}

/// clippy over every target, default features and all features.
///
/// # Errors
///
/// On any warning.
pub fn clippy(root: &Path) -> Result<()> {
    group("clippy (default features, all targets)", || {
        cargo(
            root,
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        )
        .run()
    })?;
    group("clippy (all features, all targets)", || {
        cargo(
            root,
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
        )
        .run()
    })
}

/// The feature sets of `ci/feature-sets.txt`: one per line, `-` for the
/// empty set, `#` comments and blank lines skipped.
#[must_use]
pub fn parse_feature_sets(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            if l == "-" {
                String::new()
            } else {
                l.to_owned()
            }
        })
        .collect()
}

/// Every feature set compiles warning-free (RISKS R14), then the library
/// unit tests run in each profile.
///
/// # Errors
///
/// On any warning or failing test.
pub fn features(root: &Path) -> Result<()> {
    let sets = parse_feature_sets(&fs::read_string(root.join("ci/feature-sets.txt"))?);
    for set in &sets {
        group(&format!("--no-default-features --features '{set}'"), || {
            cargo(
                root,
                [
                    "clippy",
                    "--lib",
                    "--no-default-features",
                    "--features",
                    set,
                    "--",
                    "-D",
                    "warnings",
                ],
            )
            .run()
        })?;
    }
    for profile in PROFILES {
        group(&format!("library unit tests, {profile} profile"), || {
            cargo(root, ["test", "--lib"])
                .args(util::profile_flags(profile))
                .run()
        })?;
    }
    Ok(())
}

/// `cargo test --workspace` against the pinned oracle, optionally with
/// the hidden `vm` feature (ADR 0005 Stage 2).
///
/// Locally, an oracle that is not the 3.54.1 pin skips the one pin-only
/// test with a warning. In CI the pin is required.
///
/// # Errors
///
/// On a failing test, or a missing pin in CI.
pub fn test(root: &Path, vm: bool) -> Result<()> {
    let oracle = util::oracle_path(root);
    let pin = util::oracle_is_pin(&oracle);
    if !pin && util::in_ci() {
        bail!(
            "the oracle at {} is not SQLite {}: run `cargo xtask oracle` first",
            oracle.display(),
            util::ORACLE_VERSION
        );
    }
    let title = if vm {
        "tests (workspace, --features vm)"
    } else {
        "tests (workspace)"
    };
    group(title, || {
        let mut cmd = cargo(root, ["test", "--workspace", "--no-fail-fast"]);
        if vm {
            cmd = cmd.args(["--features", "vm"]);
        }
        if !pin {
            // Local convenience only: CI always runs against the real pin.
            eprintln!(
                "WARNING: oracle at {} is not the {} pin; skipping the pin-only test {PIN_ONLY_TEST}",
                oracle.display(),
                util::ORACLE_VERSION
            );
            cmd = cmd.args(["--", "--skip", PIN_ONLY_TEST]);
        }
        cmd.env("HIPP_ORACLE", &oracle).run()
    })
}

/// Args to skip the pin-only test when `oracle` is not the pin.
#[must_use]
pub fn pin_skip_args(root: &Path) -> Vec<&'static str> {
    if util::oracle_is_pin(&util::oracle_path(root)) {
        Vec::new()
    } else {
        vec!["--", "--skip", PIN_ONLY_TEST]
    }
}

/// The library builds for each `no_std` target in every profile.
///
/// With no `targets`, all four are built and a target that is not
/// installed is skipped with a note. A target named explicitly must be
/// installed.
///
/// # Errors
///
/// On a build failure or a missing named target.
pub fn no_std(root: &Path, targets: &[String]) -> Result<()> {
    let explicit = !targets.is_empty();
    let targets: Vec<String> = if explicit {
        targets.to_vec()
    } else {
        NO_STD_TARGETS.iter().map(|t| (*t).to_owned()).collect()
    };
    let installed = installed_targets();
    for target in &targets {
        if let Some(installed) = &installed
            && !installed.iter().any(|t| t == target)
        {
            if explicit {
                bail!("target {target} is not installed: rustup target add {target}");
            }
            println!("{target}: target not installed, skipped (rustup target add {target})");
            continue;
        }
        for profile in PROFILES {
            group(&format!("{target}: {profile} profile"), || {
                cargo(root, ["build", "--lib", "--release", "--target", target])
                    .args(util::profile_flags(profile))
                    .run()
            })?;
        }
        println!("{target}: ok");
    }
    Ok(())
}

/// The installed rustup targets, or `None` without rustup.
fn installed_targets() -> Option<Vec<String>> {
    sh::cmd("rustup")
        .args(["target", "list", "--installed"])
        .output_lines()
        .ok()
}

/// miri over the arena's `unsafe` and an end-to-end engine run, on
/// nightly (`rustup toolchain install nightly --component miri,rust-src`).
///
/// # Errors
///
/// On undefined behaviour or a failing test.
pub fn miri(root: &Path) -> Result<()> {
    // `rustup run nightly` beats the pinned RUSTUP_TOOLCHAIN and
    // rust-toolchain.toml; CARGO (the pinned cargo running this task)
    // must not leak into the nightly build.
    let nightly = |args: &[&str]| {
        sh::cmd("rustup")
            .args(["run", "nightly", "cargo", "miri"])
            .args(args)
            .env_remove("CARGO")
            .dir(root)
            .echo()
    };
    group("miri setup", || nightly(&["setup"]).run())
        .context("miri needs `rustup toolchain install nightly --component miri,rust-src`")?;
    group("miri: lib unit tests (arena, record), full profile", || {
        nightly(&[
            "test",
            "--lib",
            "--no-default-features",
            "--features",
            "full",
        ])
        .run()
    })?;
    group("miri: engine end-to-end over MemStorage", || {
        let flags = ["--no-default-features", "--features", "std,full"];
        nightly(&["test"])
            .args(flags)
            .args(["--test", "smoke"])
            .env("MIRIFLAGS", "-Zmiri-disable-isolation")
            .run()?;
        nightly(&["test"])
            .args(flags)
            .args(["--test", "arenas", "--", "a9_statement_arena_exhaustion"])
            .env("MIRIFLAGS", "-Zmiri-disable-isolation")
            .run()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_sets_skip_comments_and_map_dash_to_empty() {
        let sets = parse_feature_sets("# header\n-\n\nstd\n  sql,window  \n# x\n");
        assert_eq!(sets, ["", "std", "sql,window"]);
    }

    #[test]
    fn the_checked_in_feature_sets_parse() {
        let text = include_str!("../../ci/feature-sets.txt");
        let sets = parse_feature_sets(text);
        assert_eq!(sets.first().map(String::as_str), Some(""));
        assert!(sets.iter().all(|s| !s.contains(' ')), "{sets:?}");
    }
}
