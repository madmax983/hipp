//! Helpers every task shares: the workspace root, cargo invocations,
//! GitHub Actions log groups and the job summary.

use std::path::{Path, PathBuf};

use smop::{Result, env, fs, path, sh};

/// The four library profiles, smallest first (ADR 0002 / 0004 / 0006).
pub const PROFILES: [&str; 4] = ["tiny", "full", "max", "xl"];

/// The `no_std` targets the library builds for in every profile.
pub const NO_STD_TARGETS: [&str; 4] = [
    "thumbv7em-none-eabihf",
    "thumbv6m-none-eabi",
    "riscv32imac-unknown-none-elf",
    "wasm32-unknown-unknown",
];

/// The SQLite version the differential oracle must report.
pub const ORACLE_VERSION: &str = "3.54.1";

/// The workspace root (the directory of the root `Cargo.toml`).
///
/// # Errors
///
/// When `cargo locate-project` fails (not inside the workspace).
pub fn root() -> Result<PathBuf> {
    path::workspace_root()
}

/// `cargo <args>` in the workspace root, echoed before it runs.
///
/// Uses the cargo that runs the xtask, so nested builds use the pinned
/// toolchain.
pub fn cargo<I, S>(root: &Path, args: I) -> sh::CommandBuilder
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    sh::cargo().args(args).dir(root).echo()
}

/// The `--no-default-features [--features P]` flags of a profile.
/// `default` is the default feature set (`std` + `xl`).
#[must_use]
pub fn profile_flags(profile: &str) -> Vec<String> {
    match profile {
        "default" => Vec::new(),
        "tiny" => vec!["--no-default-features".into()],
        other => vec![
            "--no-default-features".into(),
            "--features".into(),
            other.into(),
        ],
    }
}

/// True inside GitHub Actions, where `::group::` lines fold the log.
fn github_actions() -> bool {
    std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true")
}

/// Runs `f` inside a folded log group on GitHub Actions, or under a
/// `==> title` heading elsewhere.
///
/// # Errors
///
/// Whatever `f` returns.
pub fn group<T>(title: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if github_actions() {
        println!("::group::{title}");
        let out = f();
        println!("::endgroup::");
        out
    } else {
        println!("\n==> {title}");
        f()
    }
}

/// Appends markdown to the GitHub job summary, when there is one.
///
/// # Errors
///
/// When the summary file cannot be written.
pub fn summary(markdown: &str) -> Result<()> {
    if let Some(file) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        fs::append(PathBuf::from(file), markdown)?;
    }
    Ok(())
}

/// True when running under a CI system (`CI` and friends).
#[must_use]
pub fn in_ci() -> bool {
    env::is_ci()
}

/// The oracle the tests use: `$HIPP_ORACLE`, else the default build
/// location next to the checkout (`../hipp-design/oracle/sqlite3`).
#[must_use]
pub fn oracle_path(root: &Path) -> PathBuf {
    std::env::var_os("HIPP_ORACLE")
        .map_or_else(|| default_oracle_dir(root).join("sqlite3"), PathBuf::from)
}

/// Where `cargo xtask oracle` builds the oracle by default.
#[must_use]
pub fn default_oracle_dir(root: &Path) -> PathBuf {
    root.join("..").join("hipp-design").join("oracle")
}

/// True when `oracle --version` reports the pinned SQLite.
#[must_use]
pub fn oracle_is_pin(oracle: &Path) -> bool {
    sh::cmd(oracle)
        .arg("--version")
        .output()
        .is_ok_and(|v| is_pin_version(&v))
}

/// True when a `sqlite3 --version` line is the pinned version.
#[must_use]
pub fn is_pin_version(line: &str) -> bool {
    line.trim_start()
        .strip_prefix(ORACLE_VERSION)
        .is_some_and(|rest| rest.starts_with(' '))
}

/// The target directory cargo builds into (`$CARGO_TARGET_DIR` or
/// `<root>/target`).
#[must_use]
pub fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_flags_match_the_profiles() {
        assert!(profile_flags("default").is_empty());
        assert_eq!(profile_flags("tiny"), ["--no-default-features"]);
        assert_eq!(
            profile_flags("max"),
            ["--no-default-features", "--features", "max"]
        );
    }

    #[test]
    fn pin_version_is_exact() {
        assert!(is_pin_version(
            "3.54.1 2026-10-16 14:45:20 555e07ef (64-bit)"
        ));
        assert!(!is_pin_version("3.54.10 2027-01-01"));
        assert!(!is_pin_version("3.53.2 2026-01-01"));
        assert!(!is_pin_version(""));
    }

    #[test]
    fn oracle_defaults_next_to_the_checkout() {
        let root = Path::new("/w/hipp");
        assert_eq!(
            default_oracle_dir(root),
            Path::new("/w/hipp/../hipp-design/oracle")
        );
    }
}
