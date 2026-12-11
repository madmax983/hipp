//! hipp vs SQLite 3.54.1 (`bench/`, its own workspace; see
//! `docs/benchmarks.md`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use smop::{Context, Result, anyhow::bail, fs, serde_json};

use crate::util::{self, cargo, group};

fn manifest(root: &Path) -> PathBuf {
    root.join("bench/Cargo.toml")
}

/// Pull requests: lint the bench crate, check both engines agree, and
/// run every benchmark once so the harness cannot rot.
///
/// # Errors
///
/// On a lint, test or benchmark failure.
pub fn smoke(root: &Path) -> Result<()> {
    let m = manifest(root);
    let m = m.to_string_lossy();
    group("bench: fmt", || {
        cargo(root, ["fmt", "--manifest-path", &m, "--", "--check"]).run()
    })?;
    group("bench: clippy", || {
        cargo(
            root,
            [
                "clippy",
                "--manifest-path",
                &m,
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        )
        .run()
    })?;
    group("bench: both engines agree; SQLite is the pin", || {
        cargo(root, ["test", "--manifest-path", &m]).run()
    })?;
    group("bench: every benchmark runs once", || {
        cargo(root, ["bench", "--manifest-path", &m, "--", "--test"]).run()
    })
}

/// The full timed run, then the report (also into the job summary).
///
/// # Errors
///
/// On a benchmark failure or an empty report.
pub fn full(root: &Path) -> Result<()> {
    let m = manifest(root);
    group("bench: cargo bench", || {
        cargo(root, ["bench", "--manifest-path"]).arg(&m).run()
    })?;
    let rows = std::env::var("HIPP_BENCH_ROWS").unwrap_or_else(|_| "5000".into());
    let md = format!(
        "## hipp vs SQLite 3.54.1 ({rows} rows, GitHub runner: noisy, compare ratios)\n\n{}",
        report(&default_dir(root))?
    );
    println!("{md}");
    util::summary(&md)
}

/// Where criterion writes its results.
#[must_use]
pub fn default_dir(root: &Path) -> PathBuf {
    root.join("bench/target/criterion")
}

/// Formats nanoseconds with three significant digits and a unit.
#[must_use]
pub fn fmt_ns(ns: f64) -> String {
    for (unit, scale) in [("s", 1e9), ("ms", 1e6), ("µs", 1e3)] {
        if ns >= scale {
            return format!("{} {unit}", sig3(ns / scale));
        }
    }
    format!("{} ns", sig3(ns))
}

/// Three significant digits, without trailing zeros (Python's `.3g` for
/// the magnitudes a benchmark reports).
fn sig3(x: f64) -> String {
    if x == 0.0 || !x.is_finite() {
        return format!("{x}");
    }
    #[allow(clippy::cast_possible_truncation)]
    let magnitude = x.abs().log10().floor() as i32;
    let decimals = usize::try_from((2 - magnitude).max(0)).unwrap_or(0);
    let s = format!("{x:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// Median time per engine, per benchmark group.
pub type Groups = BTreeMap<String, BTreeMap<String, f64>>;

/// Reads criterion's `new/benchmark.json` + `new/estimates.json` pairs
/// under `dir`.
///
/// # Errors
///
/// When a result file cannot be read or parsed.
pub fn collect(dir: &Path) -> Result<Groups> {
    let mut groups = Groups::new();
    if !dir.exists() {
        return Ok(groups);
    }
    for path in fs::walk(dir)? {
        let is_meta = path.file_name().is_some_and(|n| n == "benchmark.json")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "new");
        if !is_meta {
            continue;
        }
        let meta: serde_json::Value = fs::read_json(&path)?;
        let est: serde_json::Value = fs::read_json(path.with_file_name("estimates.json"))?;
        let group = meta["group_id"]
            .as_str()
            .with_context(|| format!("{}: no group_id", path.display()))?;
        let function = meta["function_id"]
            .as_str()
            .with_context(|| format!("{}: no function_id", path.display()))?;
        let median = est["median"]["point_estimate"]
            .as_f64()
            .with_context(|| format!("{}: no median", path.display()))?;
        groups
            .entry(group.to_owned())
            .or_default()
            .insert(function.to_owned(), median);
    }
    Ok(groups)
}

/// The markdown table: hipp's and SQLite's medians and the ratio
/// hipp / sqlite (above 1 means hipp is slower).
#[must_use]
pub fn table(groups: &Groups) -> String {
    let mut out = String::from(
        "| benchmark | hipp | sqlite 3.54.1 | hipp / sqlite |\n|---|---:|---:|---:|\n",
    );
    for (name, g) in groups {
        let (h, s) = (g.get("hipp").copied(), g.get("sqlite").copied());
        let ratio = match (h, s) {
            (Some(h), Some(s)) if h != 0.0 && s != 0.0 => format!("{:.1}x", h / s),
            _ => "n/a".into(),
        };
        let cell = |v: Option<f64>| v.map_or_else(|| "n/a".into(), fmt_ns);
        let _ = writeln!(out, "| `{name}` | {} | {} | {ratio} |", cell(h), cell(s));
    }
    out
}

/// The report for a criterion directory.
///
/// # Errors
///
/// When there are no results, or one cannot be read.
pub fn report(dir: &Path) -> Result<String> {
    let groups = collect(dir)?;
    if groups.is_empty() {
        bail!("no criterion results under {}", dir.display());
    }
    Ok(table(&groups))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_ns_picks_the_unit() {
        assert_eq!(fmt_ns(12.345), "12.3 ns");
        assert_eq!(fmt_ns(1_234.0), "1.23 µs");
        assert_eq!(fmt_ns(2_000_000.0), "2 ms");
        assert_eq!(fmt_ns(150e9), "150 s");
        assert_eq!(fmt_ns(999.4), "999 ns");
    }

    #[test]
    fn table_has_ratio_and_gaps() {
        let mut groups = Groups::new();
        groups
            .entry("insert".into())
            .or_default()
            .extend([("hipp".to_owned(), 3_000.0), ("sqlite".to_owned(), 1_000.0)]);
        groups
            .entry("scan".into())
            .or_default()
            .insert("hipp".into(), 10.0);
        let t = table(&groups);
        assert!(t.contains("| `insert` | 3 µs | 1 µs | 3.0x |"), "{t}");
        assert!(t.contains("| `scan` | 10 ns | n/a | n/a |"), "{t}");
    }

    #[test]
    fn reads_a_criterion_tree() {
        let tmp = fs::temp_dir().expect("temp dir");
        for (engine, median) in [("hipp", 2_500.0), ("sqlite", 1_000.0)] {
            let new = tmp.path().join("point_lookup").join(engine).join("new");
            fs::create_dir_all(&new).expect("mkdir");
            fs::write_string(
                new.join("benchmark.json"),
                format!(r#"{{"group_id":"point_lookup","function_id":"{engine}"}}"#),
            )
            .expect("write");
            fs::write_string(
                new.join("estimates.json"),
                format!(r#"{{"median":{{"point_estimate":{median}}}}}"#),
            )
            .expect("write");
            // criterion's `base` copy must not be read.
            let base = new.with_file_name("base");
            fs::create_dir_all(&base).expect("mkdir");
            fs::write_string(base.join("benchmark.json"), "not json").expect("write");
        }
        let r = report(tmp.path()).expect("report");
        assert!(
            r.contains("| `point_lookup` | 2.5 µs | 1 µs | 2.5x |"),
            "{r}"
        );
        assert!(report(&tmp.path().join("missing")).is_err());
    }
}
