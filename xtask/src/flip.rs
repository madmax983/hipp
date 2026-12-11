//! The flip probe (ADR 0005 Stage 2, unit `vm_shrink`): what the full /
//! max / xl profiles would measure with the bytecode VM as the only
//! SELECT path. Build-only: `--cfg hipp_flip_probe` (with the hidden
//! `vm` feature) cuts today's read executor off at its entry points so
//! LTO drops it; the binaries are never run. A best case: the VM-backed
//! replacements the write paths would still need are not counted.
//!
//! `--s3` (ADR 0005 Stage 3, unit `s3_probe`) adds `--cfg hipp_s3_probe`,
//! which also cuts what Stage 3 deletes: the async source readers the VM
//! reaches through `Exec::Call` (`readers`), the trigger runner
//! (`triggers`), the foreign-key runner (`fk`) and the write executors
//! (`writes`). `--s3=<cat>[,<cat>...]` cuts only those categories. The
//! s3 probe builds in its own target directory (`target/flip-probe-s3`).
//!
//! `FLIP_PROBE_TARGET_DIR` overrides the target directory and
//! `FLIP_PROBE_KEEP=<dir>` copies each probe ELF there.

use std::path::{Path, PathBuf};

use smop::{Result, anyhow::bail, fs, toml};

use crate::size::{self, Measure, TARGET};
use crate::util;

/// The Stage 3 categories `--s3=` accepts.
pub const S3_CATEGORIES: [&str; 4] = ["readers", "triggers", "fk", "writes"];

/// What to cut, from the `--s3` argument (`None`: the Stage 2 probe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// The `--cfg` flags.
    pub cfgs: Vec<String>,
    /// The column label.
    pub label: String,
    /// The default target directory, under the workspace root.
    pub dir: &'static str,
}

impl Probe {
    /// Parses the `--s3` value: absent, empty (every category) or a
    /// comma list.
    ///
    /// # Errors
    ///
    /// For an unknown category.
    pub fn new(s3: Option<&str>) -> Result<Self> {
        let flip = "--cfg hipp_flip_probe".to_owned();
        Ok(match s3 {
            None => Self {
                cfgs: vec![flip],
                label: "flip probe".into(),
                dir: "target/flip-probe",
            },
            Some("") => Self {
                cfgs: vec!["--cfg hipp_s3_probe".into()],
                label: "s3 probe".into(),
                dir: "target/flip-probe-s3",
            },
            Some(cats) => {
                let mut cfgs = vec![flip];
                for c in cats.split(',').filter(|c| !c.is_empty()) {
                    if !S3_CATEGORIES.contains(&c) {
                        bail!("unknown --s3 category: {c} (expected one of {S3_CATEGORIES:?})");
                    }
                    cfgs.push(format!("--cfg hipp_s3_probe=\"{c}\""));
                }
                Self {
                    cfgs,
                    label: format!("s3 probe ({cats})"),
                    dir: "target/flip-probe-s3",
                }
            }
        })
    }

    /// `RUSTFLAGS` for the build. RUSTFLAGS replaces .cargo/config.toml's
    /// target rustflags, so the linker script is passed again.
    #[must_use]
    pub fn rustflags(&self) -> String {
        format!("-C link-arg=-Tlink.x {}", self.cfgs.join(" "))
    }
}

/// A profile's `ratchet` in the ratchet file, if it has one.
fn ratchet(text: &str, profile: &str) -> Option<u64> {
    let doc: toml::Table = toml::from_str(text).ok()?;
    let v = doc.get(profile)?.get("ratchet")?.as_integer()?;
    u64::try_from(v).ok()
}

/// One row of the probe table.
#[must_use]
pub fn row(profile: &str, ratchet: Option<u64>, size: u64) -> String {
    ratchet.map_or_else(
        || format!("| {profile} | - | {size} | - |"),
        |r| {
            let d = i128::from(size) - i128::from(r);
            format!("| {profile} | {r} | {size} | {d:+} |")
        },
    )
}

/// Builds and measures each profile (full, max and xl when empty).
///
/// # Errors
///
/// On a bad `--s3` value or a build failure.
pub fn run(root: &Path, s3: Option<&str>, profiles: &[String]) -> Result<()> {
    let probe = Probe::new(s3)?;
    let dir = std::env::var_os("FLIP_PROBE_TARGET_DIR")
        .map_or_else(|| root.join(probe.dir), PathBuf::from);
    let profiles: Vec<String> = if profiles.is_empty() {
        vec!["full".into(), "max".into(), "xl".into()]
    } else {
        profiles.to_vec()
    };
    let ratchets = fs::read_string(root.join("ci/size-ratchet.toml"))?;
    let elf = size::demo_elf(&dir);
    let mut table = vec![
        format!("| profile | ratchet | {} | probe - ratchet |", probe.label),
        "|---|---:|---:|---:|".to_owned(),
    ];
    for p in &profiles {
        util::cargo(
            root,
            [
                "build",
                "-q",
                "--profile",
                "tiny",
                "--target",
                TARGET,
                "--no-default-features",
                "--features",
                &format!("{p},vm"),
                "--bin",
                "hipp_thumb_demo",
            ],
        )
        .env("RUSTFLAGS", probe.rustflags())
        .env("CARGO_TARGET_DIR", &dir)
        .run()?;
        let (sections, symbols) = size::read_elf(&fs::read_bytes(&elf)?)?;
        let m = Measure::of(&sections, &symbols);
        table.push(row(p, ratchet(&ratchets, p), m.flash()));
        if let Some(keep) = std::env::var_os("FLIP_PROBE_KEEP") {
            fs::copy(&elf, PathBuf::from(keep).join(format!("probe-{p}.elf")))?;
        }
    }
    println!("{}", table.join("\n"));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_two_probe_by_default() {
        let p = Probe::new(None).expect("valid");
        assert_eq!(p.rustflags(), "-C link-arg=-Tlink.x --cfg hipp_flip_probe");
        assert_eq!(p.dir, "target/flip-probe");
    }

    #[test]
    fn bare_s3_cuts_everything() {
        let p = Probe::new(Some("")).expect("valid");
        assert_eq!(p.rustflags(), "-C link-arg=-Tlink.x --cfg hipp_s3_probe");
        assert_eq!(p.label, "s3 probe");
    }

    #[test]
    fn s3_categories_keep_the_flip_cuts() {
        let p = Probe::new(Some("fk,writes")).expect("valid");
        assert_eq!(
            p.rustflags(),
            r#"-C link-arg=-Tlink.x --cfg hipp_flip_probe --cfg hipp_s3_probe="fk" --cfg hipp_s3_probe="writes""#
        );
        assert_eq!(p.dir, "target/flip-probe-s3");
        assert!(Probe::new(Some("bogus")).is_err());
    }

    #[test]
    fn rows_show_the_delta() {
        assert_eq!(row("full", Some(100), 90), "| full | 100 | 90 | -10 |");
        assert_eq!(row("max", Some(100), 120), "| max | 100 | 120 | +20 |");
        assert_eq!(row("xl", None, 5), "| xl | - | 5 | - |");
    }

    #[test]
    fn ratchets_come_from_the_file() {
        let text = "[full]\nratchet = 42\n[odd]\nbudget = 1\n";
        assert_eq!(ratchet(text, "full"), Some(42));
        assert_eq!(ratchet(text, "odd"), None);
        assert_eq!(ratchet(text, "none"), None);
    }
}
