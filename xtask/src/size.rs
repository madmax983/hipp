//! The size gate and ratchet (SPEC §4.1, ADR 0001): build each profile's
//! `hipp_thumb_demo` for thumbv7em and hold its `.text + .rodata` to the
//! `ratchet` and `budget` in `ci/size-ratchet.toml`.
//!
//! The ELF reader uses only the standard library (no binutils).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use smop::{Context, Result, anyhow::bail, fs, toml};

use crate::util::{self, cargo, group};

/// The target and binary the gate measures.
pub const TARGET: &str = "thumbv7em-none-eabihf";
const BIN: &str = "hipp_thumb_demo";

/// An ELF section's name and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub size: u64,
}

/// A symbol's name and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub size: u64,
}

/// A little reader over the ELF bytes that refuses to read past the end.
struct Reader<'a> {
    data: &'a [u8],
    little: bool,
}

impl Reader<'_> {
    fn bytes<const N: usize>(&self, at: u64) -> Result<[u8; N]> {
        let start = usize::try_from(at).context("ELF offset overflows usize")?;
        let end = start.checked_add(N).context("ELF offset overflows")?;
        let slice = self.data.get(start..end).context("ELF truncated")?;
        let mut out = [0; N];
        out.copy_from_slice(slice);
        Ok(out)
    }
    fn u16(&self, at: u64) -> Result<u16> {
        let b = self.bytes(at)?;
        Ok(if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }
    fn u32(&self, at: u64) -> Result<u32> {
        let b = self.bytes(at)?;
        Ok(if self.little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }
    fn u64(&self, at: u64) -> Result<u64> {
        let b = self.bytes(at)?;
        Ok(if self.little {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        })
    }
    fn cstr(&self, at: u64) -> Result<String> {
        let start = usize::try_from(at).context("ELF offset overflows usize")?;
        let rest = self.data.get(start..).context("ELF string past the end")?;
        let len = rest
            .iter()
            .position(|&b| b == 0)
            .context("unterminated ELF string")?;
        Ok(String::from_utf8_lossy(&rest[..len]).into_owned())
    }
}

/// A raw section header.
struct Shdr {
    name: u32,
    kind: u32,
    off: u64,
    size: u64,
    link: u32,
    entsize: u64,
}

/// Reads the section and symbol tables of an ELF32 or ELF64 file.
///
/// # Errors
///
/// When the bytes are not a well-formed ELF file.
pub fn read_elf(data: &[u8]) -> Result<(Vec<Section>, Vec<Symbol>)> {
    if data.get(..4) != Some(b"\x7fELF".as_slice()) {
        bail!("not an ELF file");
    }
    let is64 = data.get(4) == Some(&2);
    let r = Reader {
        data,
        little: data.get(5) == Some(&1),
    };
    let (shoff, shentsize, shnum, shstrndx) = if is64 {
        (r.u64(0x28)?, r.u16(0x3A)?, r.u16(0x3C)?, r.u16(0x3E)?)
    } else {
        (
            u64::from(r.u32(0x20)?),
            r.u16(0x2E)?,
            r.u16(0x30)?,
            r.u16(0x32)?,
        )
    };
    let mut headers = Vec::with_capacity(usize::from(shnum));
    for i in 0..u64::from(shnum) {
        let o = shoff + i * u64::from(shentsize);
        headers.push(if is64 {
            Shdr {
                name: r.u32(o)?,
                kind: r.u32(o + 4)?,
                off: r.u64(o + 24)?,
                size: r.u64(o + 32)?,
                link: r.u32(o + 40)?,
                entsize: r.u64(o + 56)?,
            }
        } else {
            Shdr {
                name: r.u32(o)?,
                kind: r.u32(o + 4)?,
                off: u64::from(r.u32(o + 16)?),
                size: u64::from(r.u32(o + 20)?),
                link: r.u32(o + 24)?,
                entsize: u64::from(r.u32(o + 36)?),
            }
        });
    }
    let strtab = headers
        .get(usize::from(shstrndx))
        .context("bad section-name table index")?
        .off;
    let mut sections = Vec::with_capacity(headers.len());
    for h in &headers {
        sections.push(Section {
            name: r.cstr(strtab + u64::from(h.name))?,
            size: h.size,
        });
    }
    let mut symbols = Vec::new();
    for h in headers.iter().filter(|h| h.kind == 2 /* SHT_SYMTAB */) {
        let names = headers
            .get(usize::try_from(h.link)?)
            .context("bad symbol-name table index")?
            .off;
        if h.entsize == 0 {
            continue;
        }
        for i in 0..h.size / h.entsize {
            let o = h.off + i * h.entsize;
            let (name, size) = if is64 {
                (r.u32(o)?, r.u64(o + 16)?)
            } else {
                (r.u32(o)?, u64::from(r.u32(o + 8)?))
            };
            symbols.push(Symbol {
                name: r.cstr(names + u64::from(name))?,
                size,
            });
        }
    }
    Ok((sections, symbols))
}

/// What the gate measures in one binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measure {
    pub text: u64,
    pub rodata: u64,
    pub data_bss: u64,
    /// The demo allocator's static heap: caller-supplied memory, not
    /// engine statics.
    pub heap: u64,
}

impl Measure {
    /// Measures parsed ELF tables.
    #[must_use]
    pub fn of(sections: &[Section], symbols: &[Symbol]) -> Self {
        let size = |name: &str| {
            sections
                .iter()
                .find(|s| s.name == name)
                .map_or(0, |s| s.size)
        };
        let heap = symbols
            .iter()
            .filter(|s| s.name.contains(BIN) && s.name.contains("ALLOC"))
            .map(|s| s.size)
            .sum();
        Self {
            text: size(".text"),
            rodata: size(".rodata"),
            data_bss: size(".data") + size(".bss"),
            heap,
        }
    }

    /// `.text + .rodata`: what the ratchet holds.
    #[must_use]
    pub const fn flash(&self) -> u64 {
        self.text + self.rodata
    }

    /// `.data + .bss` minus the demo heap.
    #[must_use]
    pub const fn statics(&self) -> u64 {
        self.data_bss.saturating_sub(self.heap)
    }
}

/// One profile's limits from `ci/size-ratchet.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub ratchet: u64,
    pub budget: u64,
    pub statics_budget: u64,
    pub justify_over: u64,
}

impl Limits {
    /// Reads a section of the ratchet file.
    ///
    /// # Errors
    ///
    /// When the section or one of its four keys is missing.
    pub fn from_toml(text: &str, section: &str) -> Result<Self> {
        let doc: toml::Table = toml::from_str(text)?;
        let table = doc
            .get(section)
            .and_then(toml::Value::as_table)
            .with_context(|| format!("no [{section}] in the ratchet file"))?;
        let key = |k: &str| {
            table
                .get(k)
                .and_then(toml::Value::as_integer)
                .and_then(|v| u64::try_from(v).ok())
                .with_context(|| format!("[{section}] has no integer `{k}`"))
        };
        Ok(Self {
            ratchet: key("ratchet")?,
            budget: key("budget")?,
            statics_budget: key("statics_budget")?,
            justify_over: key("justify_over")?,
        })
    }
}

/// The gate's verdict: the markdown report, notes and failures.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub report: String,
    pub notes: Vec<String>,
    pub failures: Vec<String>,
}

/// Formats `n` with thousands separators, as the reports always have.
#[must_use]
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn signed(delta: i128) -> String {
    let sign = if delta < 0 { '-' } else { '+' };
    format!(
        "{sign}{}",
        thousands(u64::try_from(delta.unsigned_abs()).unwrap_or(u64::MAX))
    )
}

/// Applies the gate to a measurement (`limits` `None`: report only).
#[must_use]
pub fn judge(m: &Measure, limits: Option<&Limits>, ratchet_file: &str) -> Verdict {
    let flash = m.flash();
    let mut lines = vec![
        "| metric | bytes |".to_owned(),
        "|---|---|".to_owned(),
        format!("| .text | {} |", thousands(m.text)),
        format!("| .rodata | {} |", thousands(m.rodata)),
        format!("| **.text + .rodata** | **{}** |", thousands(flash)),
        format!("| .data + .bss | {} |", thousands(m.data_bss)),
        format!("| demo heap (excluded) | {} |", thousands(m.heap)),
        format!("| **engine statics** | **{}** |", thousands(m.statics())),
    ];
    let mut v = Verdict::default();
    if let Some(l) = limits {
        let delta = i128::from(flash) - i128::from(l.ratchet);
        lines.push(format!(
            "| ratchet | {} (Δ {}) |",
            thousands(l.ratchet),
            signed(delta)
        ));
        lines.push(format!(
            "| hard budget | {} (headroom {}) |",
            thousands(l.budget),
            signed(i128::from(l.budget) - i128::from(flash)).trim_start_matches('+')
        ));
        if flash > l.budget {
            v.failures.push(format!(
                "code size {} B exceeds the {} B hard budget",
                thousands(flash),
                thousands(l.budget)
            ));
        }
        if m.statics() > l.statics_budget {
            v.failures.push(format!(
                "engine statics {} B exceed the {} B budget",
                thousands(m.statics()),
                thousands(l.statics_budget)
            ));
        }
        if delta > 0 {
            let justify = if delta > i128::from(l.justify_over) {
                format!(
                    " (growth over {} B needs a STATUS.md entry)",
                    thousands(l.justify_over)
                )
            } else {
                String::new()
            };
            v.failures.push(format!(
                "code size {} B is {} B over the ratchet ({} B). Shrink it, or raise `ratchet` in {ratchet_file} with a justification{justify}",
                thousands(flash),
                signed(delta),
                thousands(l.ratchet)
            ));
        } else if delta < 0 {
            v.notes.push(format!(
                "size dropped {} B: lower `ratchet` to {flash} in {ratchet_file} to lock it in",
                thousands(l.ratchet - flash)
            ));
        }
    }
    v.report = lines.join("\n");
    v
}

/// Measures one ELF and applies the ratchet section `section`, printing
/// the report and adding it to the GitHub job summary.
///
/// # Errors
///
/// When the ELF cannot be read, or the gate fails.
pub fn gate(root: &Path, elf: &Path, section: &str, report_only: bool) -> Result<()> {
    let ratchet_file = "ci/size-ratchet.toml";
    let (sections, symbols) =
        read_elf(&fs::read_bytes(elf)?).with_context(|| format!("reading {}", elf.display()))?;
    let m = Measure::of(&sections, &symbols);
    let limits = if report_only {
        None
    } else {
        Some(Limits::from_toml(
            &fs::read_string(root.join(ratchet_file))?,
            section,
        )?)
    };
    let v = judge(&m, limits.as_ref(), ratchet_file);
    println!("{}", v.report);
    for n in &v.notes {
        println!("note: {n}");
    }
    let name = elf.file_name().map_or_else(
        || elf.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut md = format!("### Size gate: `{section}` ({name})\n\n{}\n\n", v.report);
    for n in &v.notes {
        let _ = write!(md, "> {n}\n\n");
    }
    for f in &v.failures {
        let _ = write!(md, "> **FAIL:** {f}\n\n");
    }
    util::summary(&md)?;
    for f in &v.failures {
        eprintln!("FAIL: {f}");
    }
    if !v.failures.is_empty() {
        bail!("size gate `{section}` failed");
    }
    Ok(())
}

/// Where `cargo build --profile tiny --target thumbv7em` puts the demo.
#[must_use]
pub fn demo_elf(target_dir: &Path) -> PathBuf {
    target_dir.join(TARGET).join("tiny").join(BIN)
}

/// Builds a profile's `hipp_thumb_demo` (`--profile tiny`, thumbv7em).
///
/// # Errors
///
/// On a build failure.
pub fn build_demo(root: &Path, profile: &str) -> Result<PathBuf> {
    cargo(
        root,
        [
            "build",
            "--profile",
            "tiny",
            "--target",
            TARGET,
            "--bin",
            BIN,
        ],
    )
    .args(util::profile_flags(profile))
    .run()?;
    Ok(demo_elf(&util::target_dir(root)))
}

/// Builds and gates each profile (tiny, full, max and xl when empty).
///
/// # Errors
///
/// On a build failure or a failed gate.
pub fn run(root: &Path, profiles: &[String], report_only: bool) -> Result<()> {
    let profiles: Vec<String> = if profiles.is_empty() {
        util::PROFILES.iter().map(|p| (*p).to_owned()).collect()
    } else {
        profiles.to_vec()
    };
    for p in &profiles {
        group(&format!("size gate: {p}"), || {
            let elf = build_demo(root, p)?;
            gate(root, &elf, p, report_only)
        })?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    /// A minimal little-endian ELF32 with `.text`, `.rodata`, `.bss`, a
    /// section-name table, a symbol table and its string table.
    fn elf32() -> Vec<u8> {
        let shstr = b"\0.text\0.rodata\0.bss\0.shstrtab\0.symtab\0.strtab\0";
        let strtab = b"\0hipp_thumb_demo::ALLOC\0other\0";
        // Symbol entries: 16 bytes each (name, value, size, info, other, shndx).
        let mut symtab = vec![0u8; 16]; // the null symbol
        for (name, size) in [(1u32, 4096u32), (24, 7)] {
            let mut e = Vec::new();
            e.extend(name.to_le_bytes());
            e.extend(0u32.to_le_bytes());
            e.extend(size.to_le_bytes());
            e.extend([0, 0, 0, 0]);
            symtab.extend(e);
        }
        let mut data = vec![0u8; 52];
        data[..4].copy_from_slice(b"\x7fELF");
        data[4] = 1; // ELF32
        data[5] = 1; // little-endian
        let shstr_off = data.len() as u32;
        data.extend(shstr);
        let sym_off = data.len() as u32;
        data.extend(&symtab);
        let str_off = data.len() as u32;
        data.extend(strtab);
        let shoff = data.len() as u32;
        // (name, type, off, size, link, entsize)
        let headers: [(u32, u32, u32, u32, u32, u32); 7] = [
            (0, 0, 0, 0, 0, 0),
            (1, 1, 0, 1000, 0, 0),                        // .text
            (7, 1, 0, 234, 0, 0),                         // .rodata
            (15, 8, 0, 5000, 0, 0),                       // .bss
            (20, 3, shstr_off, shstr.len() as u32, 0, 0), // .shstrtab
            (30, 2, sym_off, symtab.len() as u32, 6, 16), // .symtab
            (38, 3, str_off, strtab.len() as u32, 0, 0),  // .strtab
        ];
        for (name, kind, off, size, link, entsize) in headers {
            let mut h = [0u8; 40];
            h[0..4].copy_from_slice(&name.to_le_bytes());
            h[4..8].copy_from_slice(&kind.to_le_bytes());
            h[16..20].copy_from_slice(&off.to_le_bytes());
            h[20..24].copy_from_slice(&size.to_le_bytes());
            h[24..28].copy_from_slice(&link.to_le_bytes());
            h[36..40].copy_from_slice(&entsize.to_le_bytes());
            data.extend(h);
        }
        data[0x20..0x24].copy_from_slice(&shoff.to_le_bytes());
        data[0x2E..0x30].copy_from_slice(&40u16.to_le_bytes());
        data[0x30..0x32].copy_from_slice(&7u16.to_le_bytes());
        data[0x32..0x34].copy_from_slice(&4u16.to_le_bytes());
        data
    }

    #[test]
    fn reads_sections_and_symbols_of_an_elf32() {
        let (sections, symbols) = read_elf(&elf32()).expect("valid ELF");
        let m = Measure::of(&sections, &symbols);
        assert_eq!(
            m,
            Measure {
                text: 1000,
                rodata: 234,
                data_bss: 5000,
                heap: 4096
            }
        );
        assert_eq!(m.flash(), 1234);
        assert_eq!(m.statics(), 904);
        assert!(symbols.iter().any(|s| s.name == "other" && s.size == 7));
    }

    #[test]
    fn refuses_non_elf_and_truncated_input() {
        assert!(read_elf(b"MZ\0\0").is_err());
        let mut short = elf32();
        short.truncate(60);
        assert!(read_elf(&short).is_err());
        assert!(read_elf(&[]).is_err());
    }

    fn limits(ratchet: u64) -> Limits {
        Limits {
            ratchet,
            budget: 2000,
            statics_budget: 1000,
            justify_over: 10,
        }
    }

    fn measure() -> Measure {
        Measure {
            text: 1000,
            rodata: 234,
            data_bss: 5000,
            heap: 4096,
        }
    }

    #[test]
    fn at_the_ratchet_passes_silently() {
        let v = judge(&measure(), Some(&limits(1234)), "r.toml");
        assert!(v.failures.is_empty() && v.notes.is_empty(), "{v:?}");
        assert!(
            v.report.contains("| ratchet | 1,234 (Δ +0) |"),
            "{}",
            v.report
        );
    }

    #[test]
    fn growth_fails_and_large_growth_asks_for_status() {
        let v = judge(&measure(), Some(&limits(1230)), "r.toml");
        assert_eq!(v.failures.len(), 1);
        assert!(!v.failures[0].contains("STATUS.md"));
        let v = judge(&measure(), Some(&limits(1200)), "r.toml");
        assert!(v.failures[0].contains("+34 B over the ratchet"), "{v:?}");
        assert!(v.failures[0].contains("STATUS.md"));
    }

    #[test]
    fn shrinking_notes_the_new_ratchet() {
        let v = judge(&measure(), Some(&limits(1300)), "r.toml");
        assert!(v.failures.is_empty());
        assert_eq!(
            v.notes,
            ["size dropped 66 B: lower `ratchet` to 1234 in r.toml to lock it in"]
        );
    }

    #[test]
    fn budgets_fail_independently_of_the_ratchet() {
        let mut m = measure();
        m.text = 3000;
        m.heap = 0;
        let mut l = limits(5000);
        l.budget = 2000;
        let v = judge(&m, Some(&l), "r.toml");
        assert_eq!(v.failures.len(), 2, "{v:?}");
        assert!(v.report.contains("headroom -1,234"), "{}", v.report);
    }

    #[test]
    fn report_only_has_no_verdict() {
        let v = judge(&measure(), None, "r.toml");
        assert!(v.failures.is_empty() && v.notes.is_empty());
        assert!(!v.report.contains("ratchet"));
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn the_checked_in_ratchet_file_has_every_profile() {
        let text = include_str!("../../ci/size-ratchet.toml");
        for p in util::PROFILES {
            let l = Limits::from_toml(text, p).expect("profile section");
            assert!(l.ratchet <= l.budget, "{p}: ratchet over budget");
        }
        assert!(Limits::from_toml(text, "nope").is_err());
    }
}
