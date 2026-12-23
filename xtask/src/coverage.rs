//! Line and region coverage of the core crate (`src/`) under the whole
//! workspace test suite, using only the pinned toolchain's `llvm-tools`
//! component (no coverage driver to drift from the compiler's profile
//! format).

use std::path::{Path, PathBuf};

use smop::{Context, Result, anyhow::bail, fs, serde_json, sh};

use crate::{gates, util};

/// Files the report leaves out: dependencies, the standard library,
/// tests, examples and the other workspace packages.
const IGNORE: &str = r"(/\.cargo/|/rustc/|/rustlib/|/tests/|/examples/|hipp-cli/|hipp-capi/|runtimes/|xtask/|src/bin/)";

/// `rustc`: `$RUSTC`, else the one on `PATH` (the pinned toolchain).
fn rustc() -> sh::CommandBuilder {
    sh::cmd(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
}

/// The directory holding the pinned toolchain's `llvm-profdata` and
/// `llvm-cov`.
fn llvm_tools() -> Result<PathBuf> {
    let host = rustc()
        .arg("-vV")
        .output_lines()?
        .into_iter()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .context("`rustc -vV` printed no host")?;
    let sysroot = rustc().args(["--print", "sysroot"]).output()?;
    let tools = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(host)
        .join("bin");
    if !tools.join("llvm-profdata").exists() {
        bail!("llvm-tools missing: rustup component add llvm-tools");
    }
    Ok(tools)
}

/// The test executables in `cargo test --no-run --message-format=json`
/// output, first seen first, without repeats.
#[must_use]
pub fn executables(cargo_json: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for line in cargo_json.lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg["reason"] != "compiler-artifact" {
            continue;
        }
        if let Some(exe) = msg["executable"].as_str()
            && !seen.iter().any(|s| s == exe)
        {
            seen.push(exe.to_owned());
        }
    }
    seen
}

/// The line-coverage percentage on the `TOTAL` row of `llvm-cov report`
/// (the fourth column from the end).
#[must_use]
pub fn total_line_percent(summary: &str) -> Option<f64> {
    let row = summary.lines().find(|l| l.starts_with("TOTAL"))?;
    let cols: Vec<&str> = row.split_whitespace().collect();
    let col = cols.get(cols.len().checked_sub(4)?)?;
    col.trim_end_matches('%').parse().ok()
}

/// Runs the instrumented suite and writes `target/coverage/summary.txt`
/// and `target/coverage/lcov.info`; fails under `fail_under` percent.
///
/// # Errors
///
/// On a failing test, missing `llvm-tools`, or coverage under the bar.
pub fn run(root: &Path, fail_under: Option<f64>) -> Result<()> {
    let tools = llvm_tools()?;
    let out = root.join("target/coverage");
    let profraw = out.join("profraw");
    fs::remove_if_exists(&profraw)?;
    fs::create_dir_all(&profraw)?;
    // Host-only build, so overriding RUSTFLAGS cannot drop the thumbv7em
    // linker flags from .cargo/config.toml.
    let instrumented = |args: &[&str]| {
        util::cargo(root, args)
            .env("CARGO_TARGET_DIR", out.join("build"))
            .env("RUSTFLAGS", "-C instrument-coverage")
            .env("LLVM_PROFILE_FILE", profraw.join("%p-%m.profraw"))
            .env("HIPP_ORACLE", util::oracle_path(root))
    };
    let skip = gates::pin_skip_args(root);
    util::group("coverage: instrumented workspace tests", || {
        instrumented(&["test", "--workspace", "--no-fail-fast"])
            .args(&skip)
            .run()
    })?;

    let raws: Vec<PathBuf> = fs::walk(&profraw)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "profraw"))
        .collect();
    let profdata = out.join("hipp.profdata");
    sh::cmd(tools.join("llvm-profdata"))
        .args(["merge", "-sparse"])
        .args(&raws)
        .arg("-o")
        .arg(&profdata)
        .run()?;

    let json = instrumented(&["test", "--workspace", "--no-run", "--message-format=json"])
        .quiet()
        .output()?;
    // llvm-cov takes the first binary positionally, the rest via -object.
    let mut objects = Vec::new();
    for (i, exe) in executables(&json).into_iter().enumerate() {
        if i > 0 {
            objects.push("-object".to_owned());
        }
        objects.push(exe);
    }
    if objects.is_empty() {
        bail!("cargo reported no test executables");
    }
    let llvm_cov = |verb: &str| {
        sh::cmd(tools.join("llvm-cov"))
            .arg(verb)
            .arg("--instr-profile")
            .arg(&profdata)
            .arg(format!("--ignore-filename-regex={IGNORE}"))
    };
    let summary = llvm_cov("report")
        .arg("--summary-only")
        .args(&objects)
        .output()?;
    println!("{summary}");
    fs::write_string(out.join("summary.txt"), &summary)?;
    let lcov = llvm_cov("export")
        .arg("--format=lcov")
        .args(&objects)
        .output()?;
    fs::write_string(out.join("lcov.info"), lcov + "\n")?;
    util::summary(&format!(
        "### Coverage (core crate)\n\n```\n{summary}\n```\n"
    ))?;

    if let Some(bar) = fail_under {
        let pct = total_line_percent(&summary).context("no TOTAL row in the coverage report")?;
        if pct < bar {
            bail!("line coverage {pct}% is below {bar}%");
        }
        println!("line coverage {pct}% (bar {bar}%)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executables_are_deduplicated_in_order() {
        let json = r#"{"reason":"compiler-artifact","executable":"/t/a"}
not json
{"reason":"compiler-artifact","executable":null}
{"reason":"build-script-executed","executable":"/t/x"}
{"reason":"compiler-artifact","executable":"/t/b"}
{"reason":"compiler-artifact","executable":"/t/a"}"#;
        assert_eq!(executables(json), ["/t/a", "/t/b"]);
    }

    #[test]
    fn total_line_percent_reads_the_lines_column() {
        let summary = "Filename  Regions Missed Cover Functions Missed Executed Lines Missed Cover Branches Missed Cover\n\
            TOTAL 1000 100 90.00% 50 5 90.00% 2000 300 85.00% 0 0 -\n";
        assert_eq!(total_line_percent(summary), Some(85.0));
        assert_eq!(total_line_percent("no total here"), None);
        assert_eq!(total_line_percent("TOTAL 1"), None);
    }
}
