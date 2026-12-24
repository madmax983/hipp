//! The pin shell's query result formatter (`ext/qrf/qrf.c` of SQLite
//! 3.54.1), rendered byte for byte (v0.17, `shell` unit and #65).
//!
//! [`Spec`] is the pin's `sqlite3_qrf_spec`: a layout ([`Style`]) and
//! every knob `.mode` turns (text, title and blob encodings, control
//! character escapes, separators, limits, wrapping, alignment,
//! borders). `crate::mode` fills one from the named modes. [`Emit`]
//! then writes a result: row by row in the streaming layouts, all at
//! once in the columnar ones (`box`, `column`, `table`, `markdown`),
//! which size their columns from every row.

use std::io::Write;

/// One result value, owned (the statement's row is gone by the time a
/// columnar mode lays its rows out).
#[derive(Debug, Clone)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl Val {
    /// The owned copy of a statement's value.
    pub fn of(v: hipp::Value<'_>) -> Val {
        match v {
            hipp::Value::Null => Val::Null,
            hipp::Value::Integer(i) => Val::Int(i),
            hipp::Value::Real(f) => Val::Real(f),
            hipp::Value::Text(t) => Val::Text(t.to_vec()),
            hipp::Value::Blob(b) => Val::Blob(b.to_vec()),
        }
    }

    /// The value as text (`sqlite3_column_text`): NULL as none, a text up
    /// to its first NUL.
    pub fn text(&self) -> Vec<u8> {
        match self {
            Val::Null => Vec::new(),
            Val::Int(i) => i.to_string().into_bytes(),
            Val::Real(f) => crate::fmt_real(*f).into_bytes(),
            Val::Text(t) => c_text(t).to_vec(),
            Val::Blob(b) => b.clone(),
        }
    }

    /// The borrowed form, for the `.dump` literal writer.
    pub fn as_value(&self) -> hipp::Value<'_> {
        match self {
            Val::Null => hipp::Value::Null,
            Val::Int(i) => hipp::Value::Integer(*i),
            Val::Real(f) => hipp::Value::Real(*f),
            Val::Text(t) => hipp::Value::Text(t),
            Val::Blob(b) => hipp::Value::Blob(b),
        }
    }
}

/// A setting that is on, off or left to its default (`QRF_SW_*`).
/// `Always` is titles' alone: shown over an empty result too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Switch {
    #[default]
    Auto,
    Off,
    On,
    Always,
}

impl Switch {
    pub fn of(on: bool) -> Switch {
        if on { Switch::On } else { Switch::Off }
    }
}

/// How control characters are shown (`QRF_ESC_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Esc {
    #[default]
    Auto,
    Off,
    /// `^A`.
    Ascii,
    /// `␁`.
    Symbol,
}

/// How text and titles are written (`QRF_TEXT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextEnc {
    #[default]
    Auto,
    Plain,
    Sql,
    Csv,
    Html,
    Tcl,
    Json,
    /// SQL literals, the quotes left off where the text reads as
    /// itself.
    Relaxed,
}

/// How a BLOB is written (`QRF_BLOB_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlobEnc {
    #[default]
    Auto,
    Text,
    Sql,
    Hex,
    Tcl,
    Json,
    Size,
}

/// A column's horizontal alignment (`QRF_ALIGN_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    /// Numbers right, everything else left.
    #[default]
    Auto,
    Left,
    Center,
    Right,
}

/// The layout (`QRF_STYLE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Box,
    Column,
    Count,
    Html,
    Insert,
    Json,
    JObject,
    Line,
    List,
    Markdown,
    Off,
    Table,
}

impl Style {
    pub fn columnar(self) -> bool {
        matches!(
            self,
            Style::Box | Style::Column | Style::Markdown | Style::Table
        )
    }
}

/// The largest column width, wrap width and screen width
/// (`QRF_MAX_WIDTH`).
pub const MAX_WIDTH: i64 = 10000;

/// The formatter's settings (`sqlite3_qrf_spec`). A limit of 0 is off.
#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub esc: Esc,
    pub text: TextEnc,
    pub title: TextEnc,
    pub blob: BlobEnc,
    pub titles: Switch,
    pub word_wrap: Switch,
    pub text_jsonb: Switch,
    pub split_column: Switch,
    pub border: Switch,
    pub row_count: Switch,
    pub wrap: i64,
    pub screen_width: i64,
    pub line_limit: i64,
    pub char_limit: i64,
    pub title_limit: i64,
    pub multi_insert: i64,
    pub widths: Vec<i64>,
    pub align: Vec<Align>,
    pub colsep: Option<Vec<u8>>,
    pub rowsep: Option<Vec<u8>>,
    pub null: Option<Vec<u8>>,
    /// `.mode insert TABLE`'s table (`tab` when not set).
    pub table: Option<Vec<u8>>,
    /// The `--ifmt` and `--fpfmt` printf formats.
    pub int_fmt: Option<Vec<u8>>,
    pub fp_fmt: Option<Vec<u8>>,
}

/// What a printf format given to `--ifmt` or `--fpfmt` formats, if it
/// is one the pin accepts (`sqlite3_qrf_ckformat`): one conversion and
/// nothing else, with widths and precisions of at most three digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversion {
    Int,
    Float,
}

pub fn conversion(fmt: &[u8]) -> Option<Conversion> {
    let mut z = fmt.strip_prefix(b"%")?;
    let digits = |z: &[u8]| z.iter().take_while(|c| c.is_ascii_digit()).count();
    let flags = z.iter().take_while(|c| b"+-,#0".contains(c)).count();
    let width = digits(&z[flags..]);
    if flags > 5 || width > 3 {
        return None;
    }
    z = &z[flags + width..];
    if let Some(rest) = z.strip_prefix(b".") {
        let precision = digits(rest);
        if precision > 3 {
            return None;
        }
        z = &rest[precision..];
    }
    match z {
        [b'e' | b'E' | b'g' | b'G' | b'f'] => Some(Conversion::Float),
        [b'd' | b'x' | b'X' | b'o'] => Some(Conversion::Int),
        _ => None,
    }
}

/// `v` through a printf format `conversion` accepted.
fn formatted(fmt: &[u8], v: hipp::OwnedValue) -> Vec<u8> {
    let mut f = hipp::arena::AVec::new();
    f.extend_from_slice(fmt);
    match hipp::func::printf::<()>(&[hipp::OwnedValue::Text(f), v]) {
        Ok(hipp::OwnedValue::Text(t)) => t.as_slice().to_vec(),
        _ => Vec::new(),
    }
}

/// A JSONB value as JSON text, `None` where `b` is not JSONB: its
/// header must account for exactly its length (`qrfJsonbQuickCheck`)
/// and the engine's `json()` must read it.
fn jsonb_text(b: &[u8]) -> Option<Vec<u8>> {
    let x = usize::from(b.first()? >> 4);
    let fits = if x <= 11 {
        b.len() == 1 + x
    } else {
        let n = if x < 14 { x - 11 } else { 4 * (x - 13) };
        let size = b.get(1..=n)?;
        let sz = size
            .iter()
            .fold(0u64, |a, c| a.wrapping_shl(8) | u64::from(*c));
        sz.checked_add(n as u64 + 1) == Some(b.len() as u64)
    };
    if !fits {
        return None;
    }
    let mut v = hipp::arena::AVec::new();
    v.extend_from_slice(b);
    let f = hipp::json::JsonFn::lookup(b"json")?;
    match hipp::json::eval(f, &[(hipp::OwnedValue::Blob(v), false)]) {
        Ok((hipp::OwnedValue::Text(t), _)) => Some(t.as_slice().to_vec()),
        _ => None,
    }
}

/// The byte at `i`, 0 past the end: text here is read as the C strings
/// the pin's formatter reads.
fn at(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// A text value as the pin reads it: up to its first NUL.
fn c_text(t: &[u8]) -> &[u8] {
    &t[..t.iter().position(|c| *c == 0).unwrap_or(t.len())]
}

/// Control characters from byte `start` of `out` on, other than tab,
/// newline and the `\r` of a `\r\n`, made visible (`qrfEscape`).
fn escape(esc: Esc, out: &mut Vec<u8>, start: usize) {
    let hidden = |b: &[u8], i: usize| {
        let c = b[i];
        c < 0x20 && c != b'\t' && c != b'\n' && !(c == b'\r' && at(b, i + 1) == b'\n')
    };
    if !(start..out.len()).any(|i| hidden(out, i)) {
        return;
    }
    let b = out.split_off(start);
    for (i, &c) in b.iter().enumerate() {
        if !hidden(&b, i) {
            out.push(c);
        } else if esc == Esc::Symbol {
            out.extend_from_slice(&[0xe2, 0x90, 0x80 + c]);
        } else {
            out.extend_from_slice(&[b'^', 0x40 + c]);
        }
    }
}

fn space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// A text as an SQL literal without `unistr` (`%Q`), for `--escape off`.
fn sql_raw(t: &[u8], out: &mut Vec<u8>) {
    out.push(b'\'');
    for &c in t {
        if c == b'\'' {
            out.push(c);
        }
        out.push(c);
    }
    out.push(b'\'');
}

/// `t` in double quotes, each `"` in it doubled.
fn double_quoted(t: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &c in t {
        if c == b'"' {
            out.push(c);
        }
        out.push(c);
    }
    out.push(b'"');
}

/// Whether the csv encoding quotes a text for the byte `c`.
fn csv_quotes(c: u8) -> bool {
    c <= 0x20 || c == b'"' || c == b'\'' || c >= 0x7f
}

/// The length of the ANSI CSI sequence at `i` (`ESC [`, parameter
/// bytes 0x30-0x3f, intermediate bytes 0x20-0x2f, a final byte
/// 0x40-0x7e), if a complete one starts there.
fn csi_len(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i..i + 2) != Some(b"\x1b[") {
        return None;
    }
    let mut j = i + 2;
    while (0x30..=0x3f).contains(&at(b, j)) {
        j += 1;
    }
    while (0x20..=0x2f).contains(&at(b, j)) {
        j += 1;
    }
    (0x40..=0x7e).contains(&at(b, j)).then_some(j + 1 - i)
}

/// The next character of `b` at `i`: its byte length and display
/// width. A complete UTF-8 sequence is one character, sized by the
/// pin's width table; any other byte is a character of width 1.
fn next_char(b: &[u8], i: usize) -> (usize, usize) {
    let c = b[i];
    let need = match c {
        0xc0..=0xdf => 1,
        0xe0..=0xef => 2,
        0xf0..=0xf7 => 3,
        _ => return (1, 1),
    };
    let tail = b.get(i + 1..i + 1 + need);
    let Some(tail) = tail.filter(|t| t.iter().all(|x| x & 0xc0 == 0x80)) else {
        return (1, 1);
    };
    let mut cp = u32::from(c) & (0x3f >> need);
    for x in tail {
        cp = (cp << 6) | u32::from(x & 0x3f);
    }
    (need + 1, char_width(cp))
}

/// The display width of a code point (the pin's table: Markus Kuhn's
/// zero-width combining marks and East Asian wide ranges).
fn char_width(cp: u32) -> usize {
    let within = |t: &[(u32, u32)]| {
        t.binary_search_by(|&(lo, hi)| {
            if hi < cp {
                std::cmp::Ordering::Less
            } else if lo > cp {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
    };
    if cp < 0x300 {
        1
    } else if within(&ZERO_WIDTH) {
        0
    } else if within(&WIDE) {
        2
    } else {
        1
    }
}

/// The display width of `b` with its control characters and ANSI CSI
/// sequences taking no room (`sqlite3_qrf_wcswidth`).
pub fn width_bare(b: &[u8]) -> usize {
    let mut i = 0;
    let mut w = 0;
    while i < b.len() {
        if let Some(k) = csi_len(b, i) {
            i += k;
            continue;
        }
        let (n, cw) = next_char(b, i);
        if b[i] >= 0x20 {
            w += cw;
        }
        i += n;
    }
    w
}

/// The width of a cell's widest line, tabs going to the next multiple
/// of 8, and whether it holds a line break (`qrfDisplayWidth`).
fn cell_width(b: &[u8]) -> (usize, bool) {
    let (mut i, mut n, mut widest, mut broken) = (0, 0, 0, false);
    while i < b.len() {
        if let Some(k) = csi_len(b, i) {
            i += k;
            continue;
        }
        let (len, cw) = next_char(b, i);
        match b[i] {
            b'\t' => n = (n + 8) & !7,
            b'\n' | b'\r' => {
                broken = true;
                widest = widest.max(n);
                n = 0;
            }
            c if c < 0x20 => {}
            _ => n += cw,
        }
        i += len;
    }
    (n.max(widest), broken)
}

/// A title cut to `limit` columns with `...`, its line breaks and tabs
/// made blanks, and its width (`qrfTitleLimit`).
fn limit_title(z: &mut Vec<u8>, limit: usize) -> usize {
    let (mut i, mut n) = (0, 0);
    let mut dots = None;
    let mut cut = false;
    while i < z.len() {
        if let Some(k) = csi_len(z, i) {
            i += k;
            continue;
        }
        if matches!(z[i], b'\t' | b'\n' | b'\r') {
            z[i] = b' ';
        }
        if z[i] < 0x20 {
            i += 1;
            continue;
        }
        let (len, cw) = next_char(z, i);
        // (A character past ASCII is measured by its bytes here, and an
        // ASCII one starts the dots a column later: as the pin has it.)
        let (early, over) = if z[i] < 0x80 {
            (n + 3 >= limit, n == limit)
        } else {
            (n + len + 3 > limit, n + len > limit)
        };
        if early && dots.is_none() {
            dots = Some(i);
        }
        if over {
            cut = true;
            break;
        }
        i += len;
        n += cw;
    }
    if cut {
        z.truncate(i);
        if let Some(d) = dots
            && limit >= 3
        {
            z.truncate(d);
            z.extend_from_slice(b"...");
        }
    }
    n
}

/// `text` cut or padded to `|w|` columns, on the left where `w` is
/// negative (`qrfWidthPrint`).
pub fn width_print(text: &[u8], w: i64, out: &mut Vec<u8>) {
    let aw = usize::try_from(w.unsigned_abs().min(10_000_000)).unwrap_or(0);
    let (mut i, mut n) = (0, 0);
    while i < text.len() {
        let c = text[i];
        if c & 0xc0 == 0xc0 {
            let (len, cw) = next_char(text, i);
            if cw + n > aw {
                break;
            }
            i += len;
            n += cw;
        } else if let Some(k) = csi_len(text, i) {
            i += k;
        } else if n >= aw {
            break;
        } else {
            n += 1;
            i += 1;
        }
    }
    let blank = aw.saturating_sub(n);
    if w < 0 {
        out.resize(out.len() + blank, b' ');
    }
    out.extend_from_slice(&text[..i]);
    if w >= 0 {
        out.resize(out.len() + blank, b' ');
    }
}

/// One output line of a cell: how many bytes it takes, how wide they
/// are and where the next line starts.
struct Line {
    this: usize,
    wide: usize,
    next: usize,
}

/// The first line of `z` in a column of `w` (`qrfWrapLine`): to a line
/// break or as much as fits, and with `words` cut back to a blank, or
/// to a change between word and other characters, in its second half.
fn wrap_line(z: &[u8], w: usize, words: bool) -> Line {
    if z.is_empty() {
        return Line {
            this: 0,
            wide: 0,
            next: 0,
        };
    }
    let mut n = 0;
    let mut c = 0;
    let mut i = 0;
    while n <= w {
        c = at(z, i);
        if c >= 0xc0 {
            let (len, cw) = next_char(z, i);
            if cw + n > w {
                break;
            }
            i += len;
            n += cw;
            continue;
        }
        if c >= b' ' {
            if n == w {
                break;
            }
            n += 1;
            i += 1;
            continue;
        }
        if c == 0 || c == b'\n' {
            break;
        }
        if c == b'\r' && at(z, i + 1) == b'\n' {
            i += 1;
            c = b'\n';
            break;
        }
        if c == b'\t' {
            let cw = 8 - (n & 7);
            if n + cw > w {
                break;
            }
            n += cw;
        } else if let Some(k) = csi_len(z, i) {
            i += k - 1;
        } else if n == w {
            break;
        } else {
            n += 1;
        }
        i += 1;
    }
    if c == 0 || c == b'\n' {
        return Line {
            this: i,
            wide: n,
            next: i + usize::from(c == b'\n'),
        };
    }
    let next = at(z, i);
    if words && next != 0 && !space(next) && alnum(c) == alnum(next) {
        let half = i / 2;
        let mut k = (half..i).rev().find(|k| space(z[*k]));
        if k.is_none() && half > 0 {
            k = (half..=i)
                .rev()
                .find(|k| alnum(z[k - 1]) != alnum(at(z, *k)) && at(z, *k) & 0xc0 != 0x80);
        }
        if let Some(k) = k {
            i = k;
            n = cell_width(&z[..k]).0;
        }
    }
    let this = i;
    while matches!(at(z, i), b' ' | b'\t' | b'\r') {
        i += 1;
    }
    if i == 0 {
        // A character wider than its column: alone on a line, where the
        // pin never gets past it.
        let (len, cw) = next_char(z, 0);
        return Line {
            this: len,
            wide: cw,
            next: len,
        };
    }
    Line {
        this,
        wide: n,
        next: i,
    }
}

/// A cell's line with its tabs expanded and what control characters
/// are left shown as symbols (`qrfAppendWithTabs`).
fn append_with_tabs(b: &[u8], out: &mut Vec<u8>) {
    let (mut i, mut col) = (0, 0);
    while i < b.len() {
        if let Some(k) = csi_len(b, i) {
            out.extend_from_slice(&b[i..i + k]);
            i += k;
            continue;
        }
        let (len, cw) = next_char(b, i);
        match b[i] {
            b'\t' => {
                let k = 8 - (col & 7);
                out.resize(out.len() + k, b' ');
                col += k;
            }
            b'\r' if i + 1 == b.len() => {}
            c if c < 0x20 => {
                col += 1;
                out.extend_from_slice(&[0xe2, 0x90, 0x80 + c]);
            }
            _ => {
                out.extend_from_slice(&b[i..i + len]);
                col += cw;
            }
        }
        i += len;
    }
}

/// Trailing blanks dropped.
fn rtrim(out: &mut Vec<u8>) {
    while out.last() == Some(&b' ') {
        out.pop();
    }
}

fn blanks(out: &mut Vec<u8>, n: usize) {
    out.resize(out.len() + n, b' ');
}

/// `(N row)` / `(N rows)`, inside the comment marks a layout gives.
fn count_line(out: &mut Vec<u8>, open: &str, n: usize, close: &str) {
    let s = if n == 1 { "" } else { "s" };
    out.extend_from_slice(format!("{open}{n} row{s}{close}\n").as_bytes());
}

/// A cell of a columnar layout: its text, width and whether it holds a
/// number.
#[derive(Default)]
struct Cell {
    text: Vec<u8>,
    width: usize,
    num: bool,
}

/// A column of a columnar layout: its width, its widest cell's natural
/// width, and whether `.width` fixed it.
#[derive(Default, Clone, Copy)]
struct Col {
    w: usize,
    natural: usize,
    align: Align,
    fixed: bool,
}

/// One result being written. A mode's layout ([`Style`]) and settings
/// come resolved from [`Emit::new`]; the streaming layouts write each
/// row as it comes, the columnar ones keep the cells until `finish`.
pub struct Emit {
    style: Style,
    s: Spec,
    colsep: Vec<u8>,
    rowsep: Vec<u8>,
    null: Vec<u8>,
    names: Vec<Vec<u8>>,
    count: usize,
    /// Written and not yet passed on.
    out: Vec<u8>,
    /// `.dump`'s table, and the columns it names, as they are written.
    pub into: Option<Vec<u8>>,
    /// Bytes in the multi-row INSERT being written, 0 between them.
    in_insert: usize,
    /// The line layout's names, cut to the title limit, and the widest.
    line_names: Option<(Vec<Vec<u8>>, usize)>,
    cells: Vec<Cell>,
    cols: Vec<Col>,
    multi_row: bool,
}

impl Emit {
    /// The settings with every `Auto` settled (`qrfInitialize`).
    pub fn new(style: Style, spec: &Spec, names: Vec<Vec<u8>>) -> Emit {
        let mut s = spec.clone();
        let mut null = s.null.clone().unwrap_or_default();
        match style {
            Style::Json | Style::JObject => {
                s.text = TextEnc::Json;
                null = b"null".to_vec();
            }
            Style::Html => {
                s.text = TextEnc::Html;
                null = b"null".to_vec();
            }
            Style::Insert => {
                s.text = TextEnc::Sql;
                null = b"NULL".to_vec();
            }
            _ => {}
        }
        if s.esc == Esc::Auto {
            s.esc = Esc::Ascii;
        }
        if s.text == TextEnc::Auto {
            s.text = TextEnc::Plain;
        }
        if s.title == TextEnc::Auto {
            s.title = match style {
                Style::Box | Style::Column | Style::Table => TextEnc::Plain,
                _ => s.text,
            };
        }
        if s.titles == Switch::Auto {
            s.titles = Switch::of(style.columnar());
        }
        let colsep = s.colsep.take().unwrap_or_else(|| {
            match style {
                Style::List => b"|".as_slice(),
                Style::Line => b": ",
                _ => b",",
            }
            .to_vec()
        });
        let rowsep = s.rowsep.take().unwrap_or_else(|| b"\n".to_vec());
        let cols = vec![Col::default(); names.len()];
        let mut e = Emit {
            style,
            s,
            colsep,
            rowsep,
            null,
            names,
            count: 0,
            out: Vec::new(),
            into: None,
            in_insert: 0,
            line_names: None,
            cells: Vec::new(),
            cols,
            multi_row: false,
        };
        if style.columnar() && e.s.titles >= Switch::On {
            e.load_titles();
        }
        e
    }

    fn flush(&mut self, w: &mut dyn Write) {
        let _ = w.write_all(&self.out);
        self.out.clear();
    }

    /// Write one row (or keep it, for a columnar layout).
    pub fn row(&mut self, vals: &[Val], w: &mut dyn Write) {
        if self.style.columnar() {
            for (i, v) in vals.iter().enumerate() {
                let mut text = Vec::new();
                self.value(v, Some(&mut text), w);
                let (width, broken) = cell_width(&text);
                self.multi_row |= broken;
                if let Some(c) = self.cols.get_mut(i) {
                    c.natural = c.natural.max(width);
                }
                self.cells.push(Cell {
                    text: c_text(&text).to_vec(),
                    width,
                    num: matches!(v, Val::Int(_) | Val::Real(_)),
                });
            }
        } else {
            self.simple_row(vals, w);
            self.flush(w);
        }
        self.count += 1;
    }

    /// The end of the result: a columnar layout's whole table, a json
    /// mode's closing bracket, the count, or the titles of an empty
    /// result.
    pub fn finish(mut self, w: &mut dyn Write) {
        let always = self.count == 0 && self.s.titles == Switch::Always;
        let counted = self.s.row_count == Switch::On;
        if self.style.columnar() {
            if self.count > 0 || always {
                self.columnar();
            }
            if counted && !self.names.is_empty() {
                count_line(&mut self.out, "(", self.count, ")");
            }
        } else if !self.names.is_empty() {
            if always {
                self.simple_title();
            }
            if counted {
                match self.style {
                    Style::Line | Style::List => {
                        if self.style == Style::Line && self.count > 0 {
                            self.out.push(b'\n');
                        }
                        count_line(&mut self.out, "(", self.count, ")");
                    }
                    Style::Html => count_line(&mut self.out, "<!-- ", self.count, " -->"),
                    Style::Insert => {
                        count_line(&mut self.out, "/* ", self.count, " inserted */");
                    }
                    _ => {}
                }
            }
        }
        match self.style {
            Style::Count => {
                let n = format!("{}\n", self.count);
                self.out.extend_from_slice(n.as_bytes());
            }
            Style::Json if self.count > 0 => self.out.extend_from_slice(b"}]\n"),
            Style::JObject if self.count > 0 => self.out.extend_from_slice(b"}\n"),
            Style::Insert if self.in_insert > 0 => self.out.extend_from_slice(b";\n"),
            _ => {}
        }
        self.flush(w);
    }

    /// The end of a result whose statement failed while stepping: the
    /// pin's formatter still finishes what it has, unless a columnar
    /// layout has no row.
    pub fn finish_failed(self, w: &mut dyn Write) {
        if self.style.columnar() && self.count == 0 {
            return;
        }
        self.finish(w);
    }

    /// Whether a text reads as itself without quotes (`qrfRelaxable`):
    /// not empty (unless NULL is shown as something), no quote or blank
    /// at an end, not what NULL is shown as, and not a number.
    fn relaxable(&self, z: &[u8]) -> bool {
        let Some((&first, &last)) = z.first().zip(z.last()) else {
            return !self.null.is_empty();
        };
        if first == b'\'' || space(first) || last == b'\'' || space(last) || self.null == z {
            return false;
        }
        let mut i = usize::from(matches!(first, b'-' | b'+'));
        if &z[i..] == b"Inf" {
            return false;
        }
        let digit = |i: usize| at(z, i).is_ascii_digit();
        if !digit(i) {
            return true;
        }
        while digit(i) {
            i += 1;
        }
        if i == z.len() {
            return false;
        }
        if z[i] == b'.' {
            i += 1;
            while digit(i) {
                i += 1;
            }
            if i == z.len() {
                return false;
            }
        }
        if matches!(z[i], b'e' | b'E') {
            i += 1;
            if matches!(at(z, i), b'+' | b'-') {
                i += 1;
            }
            if !digit(i) {
                return true;
            }
            while digit(i) {
                i += 1;
            }
        }
        i < z.len()
    }

    /// A text (up to its first NUL) in an encoding, its control
    /// characters escaped (`qrfEncodeText`).
    fn encode(&self, enc: TextEnc, t: &[u8], out: &mut Vec<u8>) {
        let z = c_text(t);
        let start = out.len();
        match enc {
            TextEnc::Relaxed if self.relaxable(z) => out.extend_from_slice(z),
            TextEnc::Relaxed | TextEnc::Sql => {
                if self.s.esc == Esc::Off {
                    sql_raw(z, out);
                } else {
                    out.extend_from_slice(&crate::dump_literal(hipp::Value::Text(z)));
                }
            }
            TextEnc::Csv => {
                let sep = &self.colsep;
                if z.is_empty()
                    || z.iter().any(|c| csv_quotes(*c))
                    || sep.is_empty()
                    || z.windows(sep.len()).any(|w| w == sep.as_slice())
                {
                    double_quoted(z, out);
                } else {
                    out.extend_from_slice(z);
                }
            }
            TextEnc::Html => {
                for &c in z {
                    match c {
                        b'<' => out.extend_from_slice(b"&lt;"),
                        b'>' => out.extend_from_slice(b"&gt;"),
                        b'&' => out.extend_from_slice(b"&amp;"),
                        b'"' => out.extend_from_slice(b"&quot;"),
                        b'\'' => out.extend_from_slice(b"&#39;"),
                        c => out.push(c),
                    }
                }
            }
            TextEnc::Tcl | TextEnc::Json => {
                out.push(b'"');
                for &c in z {
                    match c {
                        b'"' => out.extend_from_slice(b"\\\""),
                        b'\\' => out.extend_from_slice(b"\\\\"),
                        0x08 => out.extend_from_slice(b"\\b"),
                        0x0c => out.extend_from_slice(b"\\f"),
                        b'\n' => out.extend_from_slice(b"\\n"),
                        b'\r' => out.extend_from_slice(b"\\r"),
                        b'\t' => out.extend_from_slice(b"\\t"),
                        c if c < 0x20 && enc == TextEnc::Json => {
                            out.extend_from_slice(format!("\\u{c:04x}").as_bytes());
                        }
                        c if c < 0x20 => out.extend_from_slice(format!("\\{c:03o}").as_bytes()),
                        c => out.push(c),
                    }
                }
                out.push(b'"');
            }
            TextEnc::Auto | TextEnc::Plain => out.extend_from_slice(z),
        }
        if self.s.esc != Esc::Off {
            escape(self.s.esc, out, start);
        }
    }

    /// A value (`qrfRenderValue`), into `cell` or, without one, the
    /// output. A BLOB shown as its own bytes goes straight to `w` with
    /// what was written before it, and no character limit holds it.
    fn value(&mut self, v: &Val, cell: Option<&mut Vec<u8>>, w: &mut dyn Write) {
        let mut b = Vec::new();
        let mut limited = true;
        match v {
            Val::Null => b.extend_from_slice(&self.null),
            Val::Int(i) => match &self.s.int_fmt {
                Some(f) => b = formatted(f, hipp::OwnedValue::Integer(*i)),
                None => b.extend_from_slice(i.to_string().as_bytes()),
            },
            Val::Real(r) => match (&self.s.fp_fmt, self.style) {
                (Some(f), _) => b = formatted(f, hipp::OwnedValue::Real(*r)),
                (None, Style::Json | Style::JObject | Style::Insert) => {
                    b = crate::dump_literal(v.as_value());
                }
                (None, _) => b.extend_from_slice(crate::fmt_real(*r).as_bytes()),
            },
            Val::Text(t) => self.encode(self.s.text, t, &mut b),
            Val::Blob(x) => {
                let json = (self.s.text_jsonb == Switch::On)
                    .then(|| jsonb_text(x))
                    .flatten();
                if let Some(j) = json {
                    if self.s.text == TextEnc::Sql {
                        b.extend_from_slice(b"jsonb(");
                        self.encode(TextEnc::Sql, &j, &mut b);
                        b.push(b')');
                    } else {
                        self.encode(self.s.text, &j, &mut b);
                    }
                } else {
                    match self.s.blob {
                        BlobEnc::Sql => b = crate::dump_literal(v.as_value()),
                        BlobEnc::Hex => {
                            for c in x {
                                b.extend_from_slice(format!("{c:02x}").as_bytes());
                            }
                        }
                        BlobEnc::Tcl | BlobEnc::Json => {
                            b.push(b'"');
                            for c in x {
                                let e = if self.s.blob == BlobEnc::Json {
                                    format!("\\u{c:04x}")
                                } else {
                                    format!("\\{c:03o}")
                                };
                                b.extend_from_slice(e.as_bytes());
                            }
                            b.push(b'"');
                        }
                        BlobEnc::Size => {
                            b.extend_from_slice(format!("({}-byte blob)", x.len()).as_bytes());
                        }
                        BlobEnc::Auto | BlobEnc::Text => {
                            self.flush(w);
                            limited = cell.is_some();
                            if self.s.esc == Esc::Off {
                                let _ = w.write_all(x);
                            } else {
                                b.extend_from_slice(x);
                                escape(self.s.esc, &mut b, 0);
                                if cell.is_none() {
                                    let _ = w.write_all(&b);
                                    b.clear();
                                }
                            }
                        }
                    }
                }
            }
        }
        if limited {
            self.limit_chars(&mut b);
        }
        cell.unwrap_or(&mut self.out).extend_from_slice(&b);
    }

    /// A value past the character limit cut there, with `...`.
    fn limit_chars(&self, b: &mut Vec<u8>) {
        let limit = usize::try_from(self.s.char_limit).unwrap_or(0);
        if limit == 0 || b.len() <= limit {
            return;
        }
        let limit = limit.max(4);
        let (mut i, mut w) = (0, 0);
        while i < b.len() && b[i] != 0 {
            if let Some(k) = csi_len(b, i) {
                i += k;
                continue;
            }
            let (len, cw) = next_char(b, i);
            if b[i] >= 0x20 {
                w += cw;
            }
            if w > limit {
                b.truncate(i);
                b.extend_from_slice(b"...");
                return;
            }
            i += len;
        }
    }

    /// The title line of a streaming layout (`qrfSimpleTitle`).
    fn simple_title(&mut self) {
        let mut b = Vec::new();
        match self.style {
            Style::Html => {
                b.extend_from_slice(b"<tr>");
                for n in &self.names {
                    b.extend_from_slice(b"\n<th>");
                    self.encode(TextEnc::Html, n, &mut b);
                }
                b.extend_from_slice(b"\n</tr>\n");
            }
            Style::List => {
                for (i, n) in self.names.iter().enumerate() {
                    if i > 0 {
                        b.extend_from_slice(&self.colsep);
                    }
                    self.encode(self.s.title, n, &mut b);
                }
                b.extend_from_slice(&self.rowsep);
            }
            _ => {}
        }
        self.out.extend_from_slice(&b);
    }

    /// One row of a streaming layout (`qrfOneSimpleRow`).
    fn simple_row(&mut self, vals: &[Val], w: &mut dyn Write) {
        let first = self.count == 0;
        match self.style {
            Style::Json | Style::JObject => {
                self.out
                    .extend_from_slice(match (self.style == Style::Json, first) {
                        (true, true) => b"[{",
                        (true, false) => b"},\n{",
                        (false, true) => b"{",
                        (false, false) => b"}\n{",
                    });
                for (i, v) in vals.iter().enumerate() {
                    if i > 0 {
                        self.out.push(b',');
                    }
                    let mut b = Vec::new();
                    self.encode(
                        TextEnc::Json,
                        self.names.get(i).map_or(&[], Vec::as_slice),
                        &mut b,
                    );
                    self.out.extend_from_slice(&b);
                    self.out.push(b':');
                    self.value(v, None, w);
                }
            }
            Style::Html => {
                if first && self.s.titles >= Switch::On {
                    self.simple_title();
                }
                self.out.extend_from_slice(b"<tr>");
                for v in vals {
                    self.out.extend_from_slice(b"\n<td>");
                    self.value(v, None, w);
                }
                self.out.extend_from_slice(b"\n</tr>\n");
            }
            Style::Insert => self.insert_row(vals, w),
            Style::Line => self.line_row(vals, w),
            Style::List => {
                if first && self.s.titles >= Switch::On {
                    self.simple_title();
                }
                for (i, v) in vals.iter().enumerate() {
                    if i > 0 {
                        self.out.extend_from_slice(&self.colsep);
                    }
                    self.value(v, None, w);
                }
                self.out.extend_from_slice(&self.rowsep);
            }
            _ => {}
        }
    }

    /// A row as an INSERT, or as one more row of the INSERT before it
    /// while that one is under `--multiinsert` bytes.
    fn insert_row(&mut self, vals: &[Val], w: &mut dyn Write) {
        let most = usize::try_from(self.s.multi_insert).unwrap_or(usize::MAX);
        if self.in_insert == 0 || self.in_insert >= most {
            if self.in_insert > 0 {
                self.out.extend_from_slice(b";\n");
                self.in_insert = 0;
            }
            self.out.extend_from_slice(b"INSERT INTO ");
            if let Some(into) = &self.into {
                self.out.extend_from_slice(into);
            } else {
                let table = self.s.table.as_deref().filter(|t| !t.is_empty());
                self.out
                    .extend_from_slice(&crate::dump_name(table.unwrap_or(b"tab")));
            }
            if self.s.titles >= Switch::On {
                for (i, n) in self.names.iter().enumerate() {
                    self.out.push(if i == 0 { b'(' } else { b',' });
                    self.out.extend_from_slice(&crate::dump_name(n));
                }
                self.out.push(b')');
            }
            self.out.extend_from_slice(b" VALUES(");
        } else {
            self.out.extend_from_slice(b",\n  (");
        }
        for (i, v) in vals.iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            self.value(v, None, w);
        }
        self.in_insert += self.out.len() + 2;
        if self.in_insert >= most {
            self.out.extend_from_slice(b");\n");
            self.in_insert = 0;
        } else {
            self.out.push(b')');
        }
    }

    /// A row of the line layout: a line per column, the names right
    /// aligned, long values wrapped under themselves.
    fn line_row(&mut self, vals: &[Val], w: &mut dyn Write) {
        let limit = usize::try_from(self.s.title_limit).unwrap_or(0);
        let (names, name_w) = self.line_names.take().unwrap_or_else(|| {
            let names: Vec<Vec<u8>> = self
                .names
                .iter()
                .map(|n| {
                    let mut n = c_text(n).to_vec();
                    if limit > 0 {
                        limit_title(&mut n, limit);
                    }
                    n
                })
                .collect();
            let widest = names.iter().map(|n| width_bare(n)).max().unwrap_or(0);
            (names, widest)
        });
        if self.count > 0 {
            self.out.push(b'\n');
        }
        let indent = name_w + self.colsep.len();
        let room = match usize::try_from(self.s.screen_width).unwrap_or(0) {
            0 => i32::MAX as usize,
            n => n,
        };
        // (With no room beside the names the pin never ends; one column
        // does.)
        let room = room.saturating_sub(indent).max(1);
        let most = self.line_limit();
        for (n, v) in names.iter().zip(vals) {
            width_print(n, -(name_w as i64), &mut self.out);
            self.out.extend_from_slice(&self.colsep);
            let mut text = Vec::new();
            self.value(v, Some(&mut text), w);
            let mut z = c_text(&text);
            let mut lines = 0;
            loop {
                let l = wrap_line(z, room, self.s.word_wrap != Switch::Off);
                if lines > 0 {
                    blanks(&mut self.out, indent);
                }
                lines += 1;
                if lines > most {
                    self.out.extend_from_slice(b"...\n");
                    break;
                }
                self.out.extend_from_slice(&z[..l.this]);
                self.out.push(b'\n');
                z = &z[l.next..];
                if z.is_empty() {
                    break;
                }
            }
        }
        self.line_names = Some((names, name_w));
    }

    /// The most lines a value takes (`--linelimit`).
    fn line_limit(&self) -> usize {
        match usize::try_from(self.s.line_limit).unwrap_or(0) {
            0 => usize::MAX,
            n => n,
        }
    }

    /// The titles as a columnar layout's first row of cells.
    fn load_titles(&mut self) {
        let limit = usize::try_from(self.s.title_limit).unwrap_or(0);
        for i in 0..self.names.len() {
            let mut text = Vec::new();
            self.encode(self.s.title, &self.names[i], &mut text);
            let width = if limit > 0 {
                limit_title(&mut text, limit)
            } else {
                let (w, broken) = cell_width(&text);
                self.multi_row |= broken;
                w
            };
            self.cols[i].natural = self.cols[i].natural.max(width);
            self.cells.push(Cell {
                text,
                width,
                num: false,
            });
        }
    }

    /// The data rows' alignment (`qrfLoadAlignment`).
    fn load_alignment(&mut self) {
        for (i, c) in self.cols.iter_mut().enumerate() {
            c.align = match (self.s.align.get(i), self.s.widths.get(i)) {
                (Some(a), _) => *a,
                (None, Some(w)) if *w < 0 => Align::Right,
                _ => Align::Auto,
            };
        }
    }

    /// The columns' widths and alignments before the screen limits
    /// them.
    fn size_columns(&mut self) {
        let titled = self.s.titles != Switch::Off;
        if titled {
            for c in &mut self.cols {
                c.align = Align::Center;
            }
        } else {
            self.load_alignment();
        }
        let wrap = usize::try_from(self.s.wrap).unwrap_or(0);
        for (i, c) in self.cols.iter_mut().enumerate() {
            let set = self.s.widths.get(i).copied().unwrap_or(0);
            // (`-0`, stored as -32768, is only an alignment.)
            let mut w = if set == -32768 {
                0
            } else {
                usize::try_from(set.unsigned_abs()).unwrap_or(0)
            };
            if set < 0 && self.s.align.get(i) == Some(&Align::Auto) {
                c.align = Align::Right;
            }
            c.fixed = w > 0;
            if w == 0 {
                w = c.natural;
                if wrap > 0 && w > wrap {
                    w = wrap;
                    self.multi_row = true;
                }
            } else if (!self.multi_row || w == 1) && c.natural > w {
                self.multi_row = true;
                w = w.max(2);
            }
            c.w = w;
        }
    }

    /// The blanks between columns once a screen width has narrowed them
    /// (`qrfRestrictScreenWidth`): 2, or 0 with the widest columns cut.
    fn restrict(&mut self) -> usize {
        let n = self.cols.len();
        let screen = usize::try_from(self.s.screen_width).unwrap_or(0);
        if screen == 0 || n == 0 {
            return 2;
        }
        let column = self.style == Style::Column;
        let edges = if self.s.border == Switch::Off { 2 } else { 0 };
        let mut sum: usize = self.cols.iter().map(|c| c.w).sum();
        let sep = if column { n * 2 - 2 } else { n * 3 + 1 - edges };
        if screen >= sum + sep {
            return 2;
        }
        let sep = if column {
            n - 1
        } else {
            n + 1 - edges.min(n + 1)
        };
        let target = screen.saturating_sub(sep);
        while sum > target {
            let mut widest: Option<usize> = None;
            for (i, c) in self.cols.iter().enumerate() {
                if !c.fixed
                    && widest.is_none_or(|k| c.w > self.cols[k].w)
                    && c.w > 8
                    && (c.w > 16 || c.w * 2 > c.natural)
                {
                    widest = Some(i);
                }
            }
            let Some(k) = widest else {
                break;
            };
            let w = self.cols[k].w;
            let gain = if w >= 16 { w / 2 } else { w - 8 };
            let gain = gain.min(sum - target);
            sum -= gain;
            self.cols[k].w -= gain;
            self.multi_row = true;
        }
        0
    }

    /// One column's cells laid out in as many columns as the screen
    /// fits, down then across (`qrfSplitColumn`): the blanks between
    /// them, `None` where one column is all that fits.
    fn split(&mut self) -> Option<usize> {
        let screen = usize::try_from(self.s.screen_width).unwrap_or(0);
        let n = self.cells.len();
        let layout = |ncol: usize, cells: &[Cell]| -> Option<Vec<usize>> {
            let nr = n.div_ceil(ncol);
            let mut aw: Vec<usize> = cells
                .chunks(nr)
                .map(|c| c.iter().map(|c| c.width).max().unwrap_or(0))
                .collect();
            aw.resize(ncol, 0);
            (aw.iter().sum::<usize>() + 2 * (ncol - 1) <= screen).then_some(aw)
        };
        let mut best = None;
        let mut next = 2;
        while let Some(aw) = layout(next, &self.cells) {
            let rows = n.div_ceil(next);
            best = Some((aw, rows));
            if rows == 1 {
                break;
            }
            next += 1;
            while n.div_ceil(next) == rows {
                next += 1;
            }
        }
        let (aw, rows) = best?;
        let ncol = aw.len();
        let mut cells: Vec<Cell> = std::iter::repeat_with(Cell::default)
            .take(rows * ncol)
            .collect();
        for (i, c) in self.cells.drain(..).enumerate() {
            cells[(i % rows) * ncol + i / rows] = c;
        }
        self.cells = cells;
        let align = self.cols[0].align;
        let sum: usize = aw.iter().sum();
        self.cols = aw
            .into_iter()
            .map(|w| Col {
                w,
                natural: w,
                align,
                fixed: w > 0,
            })
            .collect();
        Some(((screen - sum) / (ncol - 1)).min(5))
    }

    /// A rule across the table: `ends` at its edges (where it has a
    /// border), `mid` between columns, `dash` along them.
    fn rule(&mut self, margin: usize, ends: [&str; 2], mid: &str, dash: &str) {
        let border = self.s.border != Switch::Off;
        for (i, c) in self.cols.iter().enumerate() {
            if i > 0 {
                self.out.extend_from_slice(mid.as_bytes());
            } else if border {
                self.out.extend_from_slice(ends[0].as_bytes());
            }
            for _ in 0..c.w + margin {
                self.out.extend_from_slice(dash.as_bytes());
            }
        }
        if border && !self.cols.is_empty() {
            self.out.extend_from_slice(ends[1].as_bytes());
        }
        self.out.push(b'\n');
    }

    /// The column layout's row of dashes under its titles.
    fn dashes(&mut self, sep: &[u8]) {
        for (i, c) in self.cols.iter().enumerate() {
            if i > 0 {
                self.out.extend_from_slice(sep);
            }
            self.out.resize(self.out.len() + c.w, b'-');
        }
        rtrim(&mut self.out);
        self.out.push(b'\n');
    }

    /// One line of a cell in its column, aligned (`qrfPrintAligned`).
    fn aligned(&mut self, col: Col, num: bool, text: &[u8], pad: usize) {
        let align = match col.align {
            Align::Auto if num => Align::Right,
            a => a,
        };
        let left = match align {
            Align::Center => pad / 2,
            Align::Right => pad,
            _ => 0,
        };
        blanks(&mut self.out, left);
        append_with_tabs(text, &mut self.out);
        blanks(&mut self.out, pad - left);
    }

    /// The whole table of a columnar layout (`qrfColumnar`).
    fn columnar(&mut self) {
        let titled = self.s.titles >= Switch::On;
        self.size_columns();
        let split = (self.cols.len() == 1
            && self.cells.len() > 1
            && self.s.split_column == Switch::On
            && self.style == Style::Column
            && self.s.titles == Switch::Off
            && self.s.screen_width > self.cols[0].w as i64 + 3)
            .then(|| self.split());
        let margin = match split {
            Some(m) => m.unwrap_or(0),
            None => self.restrict(),
        };
        let border = self.s.border != Switch::Off;
        let (start, sep, end) = match self.style {
            Style::Column => (String::new(), " ".repeat(margin.clamp(1, 5)), String::new()),
            s => {
                let bar = if s == Style::Box { "│" } else { "|" };
                let gap = if margin > 0 { " " } else { "" };
                if border || s == Style::Markdown {
                    (
                        format!("{bar}{gap}"),
                        format!("{gap}{bar}{gap}"),
                        format!("{gap}{bar}"),
                    )
                } else {
                    (gap.to_string(), format!("{gap}{bar}{gap}"), String::new())
                }
            }
        };
        let trim = self.style == Style::Column
            || (!border && matches!(self.style, Style::Box | Style::Table));
        if border {
            match self.style {
                Style::Box => self.rule(margin, ["╭", "╮"], "┬", "─"),
                Style::Table => self.rule(margin, ["+", "+"], "+", "-"),
                _ => {}
            }
        }
        let words = self.s.word_wrap != Switch::Off && self.multi_row;
        let most = self.line_limit();
        let ncol = self.cols.len();
        let cells = std::mem::take(&mut self.cells);
        let nrow = cells.len().checked_div(ncol).unwrap_or(0);
        for (r, row) in cells.chunks(ncol.max(1)).enumerate() {
            let mut rest: Vec<&[u8]> = row.iter().map(|c| c.text.as_slice()).collect();
            let mut lines = 0;
            loop {
                // (A row past the line limit ends with a line of dots.)
                let cut = lines == most;
                self.out.extend_from_slice(start.as_bytes());
                for (j, z) in rest.iter_mut().enumerate() {
                    if j > 0 {
                        self.out.extend_from_slice(sep.as_bytes());
                    }
                    let col = self.cols[j];
                    if !cut {
                        let l = wrap_line(z, col.w, words);
                        self.aligned(col, row[j].num, &z[..l.this], col.w.saturating_sub(l.wide));
                        *z = &z[l.next..];
                    } else if z.is_empty() {
                        blanks(&mut self.out, col.w);
                    } else {
                        let n = col.w.min(3);
                        self.aligned(col, row[j].num, &b"..."[..n], col.w - n);
                    }
                }
                if trim {
                    rtrim(&mut self.out);
                }
                self.out.extend_from_slice(end.as_bytes());
                self.out.push(b'\n');
                lines += 1;
                if cut || rest.iter().all(|z| z.is_empty()) {
                    break;
                }
            }
            if (r > 0 && !self.multi_row) || r + 1 >= nrow {
                continue;
            }
            let under_titles = r == 0 && titled;
            if under_titles {
                self.load_alignment();
            }
            match self.style {
                Style::Table if under_titles || self.multi_row => {
                    self.rule(margin, ["+", "+"], "+", "-");
                }
                Style::Box if under_titles => self.rule(margin, ["╞", "╡"], "╪", "═"),
                Style::Box if self.multi_row => self.rule(margin, ["├", "┤"], "┼", "─"),
                Style::Markdown if under_titles => self.rule(margin, ["|", "|"], "|", "-"),
                Style::Column if under_titles => self.dashes(sep.as_bytes()),
                Style::Column if self.multi_row => self.out.push(b'\n'),
                _ => {}
            }
        }
        let empty = self.count == 0;
        if border || empty {
            match self.style {
                Style::Box if empty => self.rule(margin, ["╘", "╛"], "╧", "═"),
                Style::Box => self.rule(margin, ["╰", "╯"], "┴", "─"),
                Style::Table => self.rule(margin, ["+", "+"], "+", "-"),
                Style::Markdown if empty => self.rule(margin, ["|", "|"], "|", "-"),
                Style::Column if empty => self.dashes(sep.as_bytes()),
                _ => {}
            }
        }
    }
}

/// A string as the pin's `.show` / `.mode` print one: in `"..."`, with
/// `\` and `"` escaped, `\t`, `\n`, `\r` named and other control bytes
/// in octal.
pub fn c_string(s: &[u8]) -> Vec<u8> {
    let mut out = vec![b'"'];
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        // (A whole UTF-8 character passes as is; a stray byte does not.)
        let (n, _) = next_char(s, i);
        if c >= 0x80 && n > 1 {
            out.extend_from_slice(&s[i..i + n]);
            i += n;
            continue;
        }
        match c {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            c if !(0x20..0x7f).contains(&c) => {
                out.extend_from_slice(format!("\\{c:03o}").as_bytes())
            }
            c => out.push(c),
        }
        i += 1;
    }
    out.push(b'"');
    out
}

/// Zero-width code points of the pin's width table (Markus Kuhn's
/// combining characters), measured on the live pin one code point at a
/// time.
const ZERO_WIDTH: [(u32, u32); 141] = [
    (0x300, 0x36f),
    (0x483, 0x486),
    (0x488, 0x489),
    (0x591, 0x5bd),
    (0x5bf, 0x5bf),
    (0x5c1, 0x5c2),
    (0x5c4, 0x5c5),
    (0x5c7, 0x5c7),
    (0x600, 0x603),
    (0x610, 0x615),
    (0x64b, 0x65e),
    (0x670, 0x670),
    (0x6d6, 0x6e4),
    (0x6e7, 0x6e8),
    (0x6ea, 0x6ed),
    (0x70f, 0x70f),
    (0x711, 0x711),
    (0x730, 0x74a),
    (0x7a6, 0x7b0),
    (0x7eb, 0x7f3),
    (0x901, 0x902),
    (0x93c, 0x93c),
    (0x941, 0x948),
    (0x94d, 0x94d),
    (0x951, 0x954),
    (0x962, 0x963),
    (0x981, 0x981),
    (0x9bc, 0x9bc),
    (0x9c1, 0x9c4),
    (0x9cd, 0x9cd),
    (0x9e2, 0x9e3),
    (0xa01, 0xa02),
    (0xa3c, 0xa3c),
    (0xa41, 0xa42),
    (0xa47, 0xa48),
    (0xa4b, 0xa4d),
    (0xa70, 0xa71),
    (0xa81, 0xa82),
    (0xabc, 0xabc),
    (0xac1, 0xac5),
    (0xac7, 0xac8),
    (0xacd, 0xacd),
    (0xae2, 0xae3),
    (0xb01, 0xb01),
    (0xb3c, 0xb3c),
    (0xb3f, 0xb3f),
    (0xb41, 0xb43),
    (0xb4d, 0xb4d),
    (0xb56, 0xb56),
    (0xb82, 0xb82),
    (0xbc0, 0xbc0),
    (0xbcd, 0xbcd),
    (0xc3e, 0xc40),
    (0xc46, 0xc48),
    (0xc4a, 0xc4d),
    (0xc55, 0xc56),
    (0xcbc, 0xcbc),
    (0xcbf, 0xcbf),
    (0xcc6, 0xcc6),
    (0xccc, 0xccd),
    (0xce2, 0xce3),
    (0xd41, 0xd43),
    (0xd4d, 0xd4d),
    (0xdca, 0xdca),
    (0xdd2, 0xdd4),
    (0xdd6, 0xdd6),
    (0xe31, 0xe31),
    (0xe34, 0xe3a),
    (0xe47, 0xe4e),
    (0xeb1, 0xeb1),
    (0xeb4, 0xeb9),
    (0xebb, 0xebc),
    (0xec8, 0xecd),
    (0xf18, 0xf19),
    (0xf35, 0xf35),
    (0xf37, 0xf37),
    (0xf39, 0xf39),
    (0xf71, 0xf7e),
    (0xf80, 0xf84),
    (0xf86, 0xf87),
    (0xf90, 0xf97),
    (0xf99, 0xfbc),
    (0xfc6, 0xfc6),
    (0x102d, 0x1030),
    (0x1032, 0x1032),
    (0x1036, 0x103a),
    (0x1058, 0x1059),
    (0x1160, 0x11ff),
    (0x135f, 0x135f),
    (0x1712, 0x1714),
    (0x1732, 0x1734),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17b4, 0x17b5),
    (0x17b7, 0x17bd),
    (0x17c6, 0x17c6),
    (0x17c9, 0x17d3),
    (0x17dd, 0x17dd),
    (0x180b, 0x180d),
    (0x18a9, 0x18a9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193b),
    (0x1a17, 0x1a18),
    (0x1b00, 0x1b03),
    (0x1b34, 0x1b34),
    (0x1b36, 0x1b3a),
    (0x1b3c, 0x1b3c),
    (0x1b42, 0x1b42),
    (0x1b6b, 0x1b73),
    (0x1dc0, 0x1dca),
    (0x1dfe, 0x1dff),
    (0x200b, 0x200f),
    (0x202a, 0x202e),
    (0x2060, 0x2063),
    (0x206a, 0x206f),
    (0x20d0, 0x20ef),
    (0x302a, 0x302f),
    (0x3099, 0x309a),
    (0xa806, 0xa806),
    (0xa80b, 0xa80b),
    (0xa825, 0xa826),
    (0xfb1e, 0xfb1e),
    (0xfe00, 0xfe0f),
    (0xfe20, 0xfe23),
    (0xfeff, 0xfeff),
    (0xfff9, 0xfffb),
    (0x10a01, 0x10a03),
    (0x10a05, 0x10a06),
    (0x10a0c, 0x10a0f),
    (0x10a38, 0x10a3a),
    (0x10a3f, 0x10a3f),
    (0x1d167, 0x1d169),
    (0x1d173, 0x1d182),
    (0x1d185, 0x1d18b),
    (0x1d1aa, 0x1d1ad),
    (0x1d242, 0x1d244),
    (0xe0001, 0xe0001),
    (0xe0020, 0xe007f),
    (0xe0100, 0xe01ef),
];

/// Double-width code points of the pin's width table (East Asian
/// wide), measured on the live pin.
const WIDE: [(u32, u32); 14] = [
    (0x1100, 0x115f),
    (0x2329, 0x232a),
    (0x2e80, 0x3029),
    (0x3030, 0x303e),
    (0x3040, 0x3098),
    (0x309b, 0xa4cf),
    (0xac00, 0xd7a3),
    (0xf900, 0xfaff),
    (0xfe10, 0xfe19),
    (0xfe30, 0xfe6f),
    (0xff00, 0xff60),
    (0xffe0, 0xffe6),
    (0x20000, 0x2fffd),
    (0x30000, 0x3fffd),
];
