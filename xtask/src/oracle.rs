//! The pinned differential oracle (decision D1): the official SQLite
//! 3.54.1 amalgamation and its CLI shell, SHA3-verified and compiled
//! with the official CLI's options (math functions, FTS, R-Tree; JSON
//! is built in).
//!
//! CI caches the result keyed on this file's hash, so a change here
//! rebuilds the oracle.

use std::path::{Path, PathBuf};

use smop::{Context, Result, anyhow::bail, fs, sh};

use crate::util;

const VERSION_NUM: &str = "3540100";
const YEAR: &str = "2026";
const SHA3_256: &str = "92281c86e2957f9b9305890f9ac04204caa7b677cc868dc326d942689df28e30";

/// The compile options of the official CLI build.
const DEFINES: [&str; 8] = [
    "-DSQLITE_THREADSAFE=0",
    "-DSQLITE_ENABLE_MATH_FUNCTIONS",
    "-DSQLITE_ENABLE_FTS4",
    "-DSQLITE_ENABLE_FTS5",
    "-DSQLITE_ENABLE_RTREE",
    "-DSQLITE_ENABLE_DBSTAT_VTAB",
    "-DSQLITE_ENABLE_EXPLAIN_COMMENTS",
    "-DSQLITE_ENABLE_PERCENTILE",
];

/// SQLite's library as an object file beside the oracle shell, for the
/// C interface's comparison (`cargo xtask capi`).
#[must_use]
pub fn object(oracle: &Path) -> PathBuf {
    oracle.with_file_name("sqlite3-library.o")
}

/// The amalgamation's download URL.
#[must_use]
pub fn url() -> String {
    format!("https://www.sqlite.org/{YEAR}/sqlite-amalgamation-{VERSION_NUM}.zip")
}

/// Builds the oracle into `out` (default `../hipp-design/oracle`), unless
/// a pinned build is already there: the CLI shell, and the library alone
/// as an object ([`object`]). Needs `curl`, `openssl`, `unzip` and
/// a C compiler (`$CC`, else `cc`).
///
/// # Errors
///
/// On a download, checksum or compile failure.
pub fn build(root: &Path, out: Option<&Path>) -> Result<PathBuf> {
    let out = out.map_or_else(|| util::default_oracle_dir(root), Path::to_path_buf);
    fs::create_dir_all(&out)?;
    let bin = out.join("sqlite3");
    let library = object(&bin);
    if util::oracle_is_pin(&bin) && library.exists() {
        println!(
            "oracle already built: {}",
            sh::cmd(&bin).arg("--version").output()?.trim()
        );
        return Ok(bin);
    }
    let work = fs::temp_dir()?;
    let zip = work
        .path()
        .join(format!("sqlite-amalgamation-{VERSION_NUM}.zip"));
    sh::cmd("curl")
        .args(["-fsSL", "--retry", "4", "--retry-delay", "2", "-o"])
        .arg(&zip)
        .arg(url())
        .echo()
        .run()?;
    let digest = sh::cmd("openssl")
        .args(["dgst", "-sha3-256", "-r"])
        .arg(&zip)
        .output()?;
    let got = digest.split_whitespace().next().unwrap_or_default();
    if got != SHA3_256 {
        bail!(
            "SHA3-256 mismatch for {}: got {got}, want {SHA3_256}",
            zip.display()
        );
    }
    sh::cmd("unzip")
        .arg("-q")
        .arg(&zip)
        .dir(work.path())
        .run()?;
    let src = work
        .path()
        .join(format!("sqlite-amalgamation-{VERSION_NUM}"));
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    // (Threadsafe, as SQLite's library is by default; the CLI's options
    // otherwise.)
    sh::cmd(&cc)
        .args(["-O2", "-c", "-DSQLITE_THREADSAFE=1"])
        .args(&DEFINES[1..])
        .arg(src.join("sqlite3.c"))
        .arg("-o")
        .arg(&library)
        .echo()
        .run()?;
    sh::cmd(cc)
        .arg("-O2")
        .arg(format!("-I{}", src.display()))
        .args(DEFINES)
        .arg(src.join("shell.c"))
        .arg(src.join("sqlite3.c"))
        .arg("-o")
        .arg(&bin)
        .args(["-lm", "-ldl"])
        .echo()
        .run()?;
    let version = sh::cmd(&bin).arg("--version").output()?;
    println!("{}", version.trim());
    if !util::is_pin_version(&version) {
        bail!("built oracle is not SQLite {}", util::ORACLE_VERSION);
    }
    Ok(bin)
}

/// Prints the version of the oracle the tests use.
///
/// # Errors
///
/// When the oracle does not run.
pub fn version(root: &Path) -> Result<()> {
    let oracle = util::oracle_path(root);
    let v = sh::cmd(&oracle)
        .arg("--version")
        .output()
        .with_context(|| format!("no oracle at {}", oracle.display()))?;
    println!("{}", v.trim());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_names_the_pinned_amalgamation() {
        assert_eq!(
            url(),
            "https://www.sqlite.org/2026/sqlite-amalgamation-3540100.zip"
        );
        assert_eq!(SHA3_256.len(), 64);
        assert_eq!(DEFINES[0], "-DSQLITE_THREADSAFE=0");
        assert_eq!(
            object(Path::new("/o/sqlite3")),
            Path::new("/o/sqlite3-library.o")
        );
        assert!(VERSION_NUM.starts_with("354"));
        assert!(util::ORACLE_VERSION.starts_with("3.54."));
    }
}
