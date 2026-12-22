//! The C interface (`hipp-capi`, ADR 0010): laying it out as a
//! libsqlite3, and comparing it with SQLite's own.
//!
//! The comparison compiles each C program of `hipp-capi/probes/` twice,
//! against the pinned SQLite 3.54.1 and against hipp, runs both in empty
//! directories and requires the same output. It also requires hipp to
//! export every function SQLite does, but for the hooks ADR 0010 leaves
//! out.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use smop::{Context, Result, anyhow::bail, fs, sh};

use crate::{oracle, util};

/// What hipp leaves out: these cannot report that nothing will call the
/// hook, so a program that needs one fails to link instead.
const LEFT_OUT: [&str; 4] = [
    "sqlite3_commit_hook",
    "sqlite3_rollback_hook",
    "sqlite3_update_hook",
    "sqlite3_wal_hook",
];

const PKG_CONFIG: &str = "\
Name: SQLite
Description: hipp, through SQLite's C interface
Version: 3.54.1
Libs: -L${libdir} -lsqlite3
Libs.private: -lm -ldl -lpthread
Cflags: -I${includedir}
";

fn cc() -> sh::CommandBuilder {
    sh::cmd(std::env::var_os("CC").unwrap_or_else(|| "cc".into()))
}

/// Builds the library and lays it out under `prefix` as SQLite installs:
/// `lib/libsqlite3.{so,so.0,a}`, `lib/pkgconfig/sqlite3.pc` and
/// `include/sqlite3.h`.
///
/// # Errors
///
/// When the build or a copy fails.
pub fn install(root: &Path, prefix: &Path, release: bool) -> Result<()> {
    let mut args = vec!["build", "-p", "hipp-capi"];
    if release {
        args.push("--release");
    }
    util::cargo(root, args).run()?;
    let built = util::target_dir(root).join(if release { "release" } else { "debug" });
    let lib = prefix.join("lib");
    fs::create_dir_all(lib.join("pkgconfig"))?;
    fs::create_dir_all(prefix.join("include"))?;
    for name in ["libsqlite3.so", "libsqlite3.so.0"] {
        fs::copy(built.join("libhipp_sqlite3.so"), lib.join(name))?;
    }
    fs::copy(built.join("libhipp_sqlite3.a"), lib.join("libsqlite3.a"))?;
    fs::copy(
        root.join("hipp-capi/include/sqlite3.h"),
        prefix.join("include/sqlite3.h"),
    )?;
    let full = std::path::absolute(prefix)?;
    fs::write_string(
        lib.join("pkgconfig/sqlite3.pc"),
        format!(
            "prefix={}\nlibdir=${{prefix}}/lib\nincludedir=${{prefix}}/include\n\n{PKG_CONFIG}",
            full.display()
        ),
    )?;
    println!("installed in {}", full.display());
    Ok(())
}

/// The `sqlite3_*` names an `nm` listing defines.
#[must_use]
pub fn exports(nm: &str) -> BTreeSet<String> {
    nm.lines()
        .filter_map(|l| l.split_whitespace().last())
        .filter(|n| n.starts_with("sqlite3_"))
        .map(str::to_owned)
        .collect()
}

/// The names of `pin` that `ours` should have and does not, and those of
/// [`LEFT_OUT`] that it has after all.
#[must_use]
pub fn export_problems(pin: &BTreeSet<String>, ours: &BTreeSet<String>) -> Vec<String> {
    let out = |n: &&String| LEFT_OUT.contains(&n.as_str());
    let missing = pin.difference(ours).filter(|n| !out(n));
    let extra = ours.iter().filter(out);
    missing
        .map(|n| format!("not exported: {n}"))
        .chain(extra.map(|n| format!("exported, but listed as left out: {n}")))
        .collect()
}

/// The first lines where two outputs differ, `None` when they do not.
#[must_use]
pub fn first_difference(pin: &str, ours: &str) -> Option<String> {
    let (mut pin, mut ours) = (pin.lines(), ours.lines());
    let mut number = 0;
    loop {
        number += 1;
        match (pin.next(), ours.next()) {
            (None, None) => return None,
            (x, y) if x == y => {}
            (x, y) => {
                let show = |l: Option<&str>| l.unwrap_or("(end of output)").to_owned();
                return Some(format!(
                    "line {number}:\n  SQLite: {}\n  hipp:   {}",
                    show(x),
                    show(y)
                ));
            }
        }
    }
}

/// Runs a probe in a new empty directory and returns what it printed,
/// its exit code last.
fn output(work: &Path, exe: &Path, lib: Option<&Path>) -> Result<String> {
    let dir = work.join(format!(
        "{}.d",
        exe.file_name().unwrap_or_default().to_string_lossy()
    ));
    fs::create_dir_all(&dir)?;
    let mut run = sh::cmd(exe).dir(&dir).stderr_to_stdout().quiet();
    if let Some(lib) = lib {
        run = run.env("LD_LIBRARY_PATH", lib);
    }
    let out = run.output_raw()?;
    Ok(format!(
        "{}{}\n",
        String::from_utf8_lossy(&out.stdout),
        out.status
    ))
}

/// Compares hipp's C interface with the pinned SQLite's.
///
/// # Errors
///
/// When the pin has not been built, a build fails, an export is missing
/// or a probe's output differs.
pub fn check(root: &Path) -> Result<()> {
    let pin = oracle::object(&util::oracle_path(root));
    if !pin.exists() {
        bail!(
            "no SQLite library at {}: run `cargo xtask oracle` first",
            pin.display()
        );
    }
    let prefix = util::target_dir(root).join("capi");
    util::group("capi: build", || install(root, &prefix, false))?;
    let lib = prefix.join("lib");

    let nm = |args: &[&str], file: &Path| -> Result<BTreeSet<String>> {
        let list = sh::cmd("nm").args(args).arg("--defined-only").arg(file);
        Ok(exports(&list.output()?))
    };
    let theirs = nm(&["-g"], &pin)?;
    let ours = nm(&["-D"], &lib.join("libsqlite3.so"))?;
    let mut problems = export_problems(&theirs, &ours);
    println!("{} of SQLite's {} symbols", ours.len(), theirs.len());

    let mut probes: Vec<PathBuf> = fs::walk(root.join("hipp-capi/probes"))?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    probes.sort();
    let work = fs::temp_dir()?;
    for probe in &probes {
        let name = probe
            .file_stem()
            .context("a probe without a name")?
            .to_string_lossy()
            .into_owned();
        let compile = |exe: &Path, with: &[&std::ffi::OsStr]| {
            cc().args(["-Wall", "-Wextra", "-Werror", "-Wno-unused-function"])
                .arg(format!("-I{}", prefix.join("include").display()))
                .arg(probe)
                .args(with)
                .arg("-o")
                .arg(exe)
                .args(["-lm", "-ldl", "-lpthread"])
                .run()
        };
        let (a, b, c) = (
            work.path().join(format!("{name}-sqlite")),
            work.path().join(format!("{name}-hipp-shared")),
            work.path().join(format!("{name}-hipp-static")),
        );
        compile(&a, &[pin.as_os_str()])?;
        compile(&b, &[lib.join("libsqlite3.so").as_os_str()])?;
        compile(&c, &[lib.join("libsqlite3.a").as_os_str()])?;
        let want = output(work.path(), &a, None)?;
        println!("{name}: {} lines", want.lines().count());
        for (exe, path, how) in [(&b, Some(&*lib), "shared"), (&c, None, "static")] {
            let got = output(work.path(), exe, path)?;
            if let Some(d) = first_difference(&want, &got) {
                problems.push(format!("{name} ({how} library), {d}"));
            }
        }
    }
    if !problems.is_empty() {
        bail!(
            "hipp's C interface differs from SQLite {}:\n{}",
            util::ORACLE_VERSION,
            problems.join("\n")
        );
    }
    println!("{} probes match", probes.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|&n| n.to_owned()).collect()
    }

    #[test]
    fn nm_listings_give_the_api_names() {
        let nm = "0000 T sqlite3_open\n0010 D sqlite3_version\n0020 T hipp_rs_log\n\nx.o:\n";
        assert_eq!(exports(nm), set(&["sqlite3_open", "sqlite3_version"]));
    }

    #[test]
    fn exports_are_all_or_named_as_left_out() {
        let pin = set(&["sqlite3_open", "sqlite3_step", "sqlite3_wal_hook"]);
        let ours = set(&["sqlite3_open", "sqlite3_step"]);
        assert!(export_problems(&pin, &ours).is_empty());
        assert_eq!(
            export_problems(&pin, &set(&["sqlite3_open", "sqlite3_wal_hook"])),
            [
                "not exported: sqlite3_step",
                "exported, but listed as left out: sqlite3_wal_hook"
            ]
        );
    }

    #[test]
    fn the_first_difference_is_reported() {
        assert_eq!(first_difference("a\nb\n", "a\nb\n"), None);
        let d = first_difference("a\nb\n", "a\nc\n").expect("differs");
        assert!(d.starts_with("line 2:") && d.contains("SQLite: b") && d.contains("hipp:   c"));
        let d = first_difference("a\nb\n", "a\n").expect("differs");
        assert!(d.contains("hipp:   (end of output)"));
    }
}
