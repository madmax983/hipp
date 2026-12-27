//! Every example in every profile it belongs to. Each profile example
//! checks its own output and panics on a wrong answer, so a pass means
//! every documented result in `docs/profiles/*.md` still holds.

use std::path::Path;

use smop::{Result, anyhow::bail, fs};

use crate::util::{self, cargo, group};

/// The profiles `cargo xtask examples` runs with no arguments.
pub const ALL: [&str; 6] = ["tiny", "full", "max", "xl", "default", "runtimes"];

/// The examples of a profile: its own plus every smaller profile's, since
/// a larger build must answer the smaller profiles' SQL identically.
///
/// # Errors
///
/// For an unknown profile.
pub fn examples_for(profile: &str) -> Result<Vec<&'static str>> {
    let mut list = match profile {
        "tiny" => return Ok(vec!["tiny", "custom_storage", "mem_demo"]),
        "full" => examples_for("tiny")?,
        "max" => examples_for("full")?,
        "xl" => examples_for("max")?,
        "default" => examples_for("xl")?,
        // The async-runtime examples live in their own crate (runtimes/),
        // so the core keeps zero dependencies, dev-dependencies included.
        "runtimes" => return Ok(vec!["tokio", "smol", "embassy"]),
        other => bail!("unknown profile {other:?}; expected one of {ALL:?}"),
    };
    list.extend(match profile {
        "full" => &[
            "full",
            "params",
            "bolt_workload",
            "bolt_lookup",
            "bolt_overflow",
            "bolt_distinct",
        ][..],
        "max" => &["max"][..],
        "xl" => &["xl"][..],
        _ => &["file_db", "crash_writer"][..],
    });
    Ok(list)
}

/// The cargo flags that pick a profile's examples.
fn flags_for(profile: &str) -> Vec<String> {
    if profile == "runtimes" {
        vec!["-p".into(), "hipp-runtimes".into()]
    } else {
        util::profile_flags(profile)
    }
}

/// Runs the examples of each profile (all of [`ALL`] when empty).
///
/// # Errors
///
/// For an unknown profile or a failing example.
pub fn run(root: &Path, profiles: &[String]) -> Result<()> {
    let profiles: Vec<String> = if profiles.is_empty() {
        ALL.iter().map(|p| (*p).to_owned()).collect()
    } else {
        profiles.to_vec()
    };
    let tmp = fs::temp_dir()?;
    for profile in &profiles {
        let flags = flags_for(profile);
        for example in examples_for(profile)? {
            group(&format!("[{profile}] example {example}"), || {
                let run = || {
                    cargo(root, ["run", "-q", "--example", example])
                        .args(&flags)
                        .arg("--")
                };
                match example {
                    // A profiling workload; a small n keeps it quick.
                    "bolt_workload" | "bolt_lookup" | "bolt_overflow" | "bolt_distinct" => {
                        run().arg("200").run()
                    }
                    "crash_writer" => {
                        // The crash-injection harness tests/crash.rs drives:
                        // set up a database, then commit a second row
                        // without a crash.
                        let db = tmp.path().join("crash.db");
                        run().arg(&db).run()?;
                        run().arg(&db).env("MODE", "insert").run()
                    }
                    _ => run().run(),
                }
            })?;
        }
    }
    println!("all examples passed: {}", profiles.join(" "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn larger_profiles_run_the_smaller_profiles_examples() {
        let mut previous: Vec<&str> = Vec::new();
        for profile in ["tiny", "full", "max", "xl", "default"] {
            let list = examples_for(profile).expect("known profile");
            assert!(
                previous.iter().all(|e| list.contains(e)),
                "{profile} drops one of {previous:?}"
            );
            assert!(list.len() > previous.len(), "{profile} adds nothing");
            previous = list;
        }
        assert!(previous.contains(&"crash_writer"));
    }

    #[test]
    fn runtimes_are_their_own_package() {
        assert_eq!(
            examples_for("runtimes").expect("known"),
            ["tokio", "smol", "embassy"]
        );
        assert_eq!(flags_for("runtimes"), ["-p", "hipp-runtimes"]);
    }

    #[test]
    fn unknown_profile_is_an_error() {
        assert!(examples_for("huge").is_err());
    }

    #[test]
    fn every_listed_example_exists() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for profile in ["default"] {
            for ex in examples_for(profile).expect("known") {
                assert!(
                    root.join("examples").join(format!("{ex}.rs")).exists(),
                    "examples/{ex}.rs missing"
                );
            }
        }
        for ex in examples_for("runtimes").expect("known") {
            assert!(
                root.join("runtimes/examples")
                    .join(format!("{ex}.rs"))
                    .exists(),
                "runtimes/examples/{ex}.rs missing"
            );
        }
    }
}
