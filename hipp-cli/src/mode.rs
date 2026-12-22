//! The pin shell's `.mode`: the named modes, their settings and the
//! command itself (`aModeInfo`, `modeChange` and `dotCmdMode` of SQLite
//! 3.54.1's `shell.c`; v0.17, #65).
//!
//! A [`Mode`] is a name from [`BUILTIN`] plus the formatter settings
//! ([`Spec`]) every `.mode` option, `.headers`, `.separator`,
//! `.nullvalue` and `.width` change. [`Modes`] adds the modes saved
//! with `--tag` and the ones `--once` puts back.

use crate::args::{ArgError, Args, boolean_value, integer_value, should_be};
use crate::render::{
    Align, BlobEnc, Conversion, Emit, Esc, MAX_WIDTH, Spec, Style, Switch, TextEnc, Val, c_string,
    conversion,
};
use std::io::Write;

/// The `--limits on` line, character and title limits.
const LIMITS_ON: (i64, i64, i64) = (5, 300, 20);

/// The tty mode's `--multiinsert`.
const TTY_MULTI_INSERT: i64 = 3000;

/// The most modes `--tag` saves (the pin's check lets one more in).
const MAX_SAVED: usize = 26;

/// Which options a mode's description names (`ModeInfo.eCx`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Other,
    Line,
    Columnar,
}

/// A built-in mode (a row of `aModeInfo`): the settings it sets, a
/// separator or NULL text of `None` keeping the one in effect.
struct Info {
    name: &'static str,
    colsep: Option<&'static [u8]>,
    rowsep: Option<&'static [u8]>,
    null: Option<&'static [u8]>,
    text: TextEnc,
    title: TextEnc,
    blob: BlobEnc,
    titles: Switch,
    style: Style,
    kind: Kind,
}

const fn info(
    name: &'static str,
    seps: [Option<&'static [u8]>; 3],
    text: TextEnc,
    titles: Switch,
    style: Style,
    kind: Kind,
) -> Info {
    Info {
        name,
        colsep: seps[0],
        rowsep: seps[1],
        null: seps[2],
        text,
        title: text,
        blob: BlobEnc::Auto,
        titles,
        style,
        kind,
    }
}

/// The pin's modes in its order. `www` is last: `.www` alone sets it.
const BUILTIN: [Info; 23] = {
    use Kind::{Columnar, Other};
    use Switch::{Always, Auto, Off};
    const NL: Option<&[u8]> = Some(b"\n");
    const COMMA: Option<&[u8]> = Some(b",");
    const EMPTY: Option<&[u8]> = Some(b"");
    const NULL: Option<&[u8]> = Some(b"NULL");
    const JNULL: Option<&[u8]> = Some(b"null");
    const TABLE: [Option<&[u8]>; 3] = [None, None, EMPTY];
    const fn tcl(mut i: Info) -> Info {
        i.blob = BlobEnc::Tcl;
        i
    }
    const fn plain_titles(mut i: Info) -> Info {
        i.title = TextEnc::Plain;
        i
    }
    let (p, sql, json) = (TextEnc::Plain, TextEnc::Sql, TextEnc::Json);
    [
        info(
            "ascii",
            [Some(b"\x1f"), Some(b"\x1e"), EMPTY],
            p,
            Off,
            Style::List,
            Other,
        ),
        info("box", TABLE, p, Always, Style::Box, Columnar),
        tcl(info(
            "c",
            [COMMA, NL, NULL],
            TextEnc::Tcl,
            Off,
            Style::List,
            Other,
        )),
        info("column", TABLE, p, Always, Style::Column, Columnar),
        info("count", [None; 3], TextEnc::Auto, Auto, Style::Count, Other),
        info(
            "csv",
            [COMMA, Some(b"\r\n"), EMPTY],
            TextEnc::Csv,
            Off,
            Style::List,
            Other,
        ),
        info("html", TABLE, TextEnc::Html, Always, Style::Html, Other),
        info("insert", [None, None, NULL], sql, Off, Style::Insert, Other),
        info("jatom", [COMMA, NL, JNULL], json, Off, Style::List, Other),
        info(
            "jobject",
            [None, NL, JNULL],
            json,
            Auto,
            Style::JObject,
            Other,
        ),
        info("json", [None, None, JNULL], json, Auto, Style::Json, Other),
        info(
            "line",
            [Some(b": "), NL, EMPTY],
            p,
            Auto,
            Style::Line,
            Kind::Line,
        ),
        info("list", [Some(b"|"), NL, EMPTY], p, Off, Style::List, Other),
        info("markdown", TABLE, p, Always, Style::Markdown, Columnar),
        info("off", [None; 3], TextEnc::Auto, Auto, Style::Off, Other),
        info("psql", TABLE, p, Always, Style::Table, Columnar),
        plain_titles(info(
            "qbox",
            [None, None, NULL],
            sql,
            Always,
            Style::Box,
            Columnar,
        )),
        info("quote", [COMMA, NL, NULL], sql, Off, Style::List, Other),
        info("split", TABLE, p, Off, Style::Column, Columnar),
        info("table", TABLE, p, Always, Style::Table, Columnar),
        info(
            "tabs",
            [Some(b"\t"), NL, EMPTY],
            TextEnc::Csv,
            Off,
            Style::List,
            Other,
        ),
        tcl(info(
            "tcl",
            [Some(b" "), NL, Some(b"\"\"")],
            TextEnc::Tcl,
            Off,
            Style::List,
            Other,
        )),
        info("www", TABLE, TextEnc::Html, Always, Style::Html, Other),
    ]
};

/// A `.mode` argument's mode: a built-in one, one saved with `--tag`,
/// or one of the shell's two defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    Builtin(usize),
    Saved(usize),
    Batch,
    Tty,
}

/// The mode in effect.
#[derive(Debug, Clone)]
pub struct Mode {
    /// The built-in mode it started from, an index of `BUILTIN`.
    base: usize,
    pub spec: Spec,
    /// `--screenwidth auto`: the terminal's width, 80 without one.
    auto_width: bool,
    /// `.headers` was used, so a mode change keeps its choice.
    headers_set: bool,
    /// `.echo on`.
    pub echo: bool,
    /// `.eqp on`: each statement's query plan shown before it runs.
    pub eqp: bool,
    /// `.explain auto`: `EXPLAIN` output has a layout of its own.
    pub explain: bool,
}

impl Mode {
    /// The shell's starting mode: `list` with no limits, or `tty`'s
    /// when it talks to a terminal.
    pub fn new(tty: bool) -> Mode {
        let mut m = Mode {
            base: 0,
            spec: Spec::default(),
            auto_width: false,
            headers_set: false,
            echo: false,
            eqp: false,
            explain: true,
        };
        m.set(if tty { "qbox" } else { "list" });
        if tty {
            m.auto_width = true;
            m.spec.text = TextEnc::Relaxed;
            m.spec.text_jsonb = Switch::On;
            m.spec.multi_insert = TTY_MULTI_INSERT;
            m.limits_on();
        }
        m
    }

    fn info(&self) -> &'static Info {
        &BUILTIN[self.base]
    }

    pub fn name(&self) -> &'static str {
        self.info().name
    }

    pub fn is(&self, name: &str) -> bool {
        self.name() == name
    }

    /// Change to a built-in mode by name (`modeChange`).
    pub fn set(&mut self, name: &str) {
        if let Some(i) = BUILTIN.iter().position(|i| i.name == name) {
            self.set_base(i);
        }
    }

    /// Take a mode's layout and keep every setting (`.excel`, `.www`).
    pub fn layout(&mut self, name: &str) {
        if let Some(i) = BUILTIN.iter().position(|i| i.name == name) {
            self.base = i;
        }
    }

    fn set_base(&mut self, base: usize) {
        self.base = base;
        let i = self.info();
        for (to, from) in [
            (&mut self.spec.colsep, i.colsep),
            (&mut self.spec.rowsep, i.rowsep),
            (&mut self.spec.null, i.null),
        ] {
            if let Some(v) = from {
                *to = Some(v.to_vec());
            }
        }
        self.spec.text = i.text;
        self.spec.title = i.title;
        self.spec.blob = i.blob;
        if !self.headers_set {
            self.spec.titles = i.titles;
        }
        let psql = i.name == "psql";
        self.spec.border = if psql { Switch::Off } else { Switch::Auto };
        self.spec.row_count = Switch::of(psql);
        let split = i.name == "split";
        self.spec.split_column = Switch::of(split);
        self.auto_width |= split;
    }

    fn limits_on(&mut self) {
        let s = &mut self.spec;
        (s.line_limit, s.char_limit, s.title_limit) = LIMITS_ON;
    }

    /// `--limits off`.
    pub fn limits_off(&mut self) {
        let s = &mut self.spec;
        (s.line_limit, s.char_limit, s.title_limit) = (0, 0, 0);
    }

    /// `--limits on|off|L,C[,T]` (`modeSetLimit`), whether it is one.
    fn limits(&mut self, arg: &str) -> bool {
        match arg {
            "on" => self.limits_on(),
            "off" => self.limits_off(),
            _ => {
                let Some((v, n)) = scan_ints(arg) else {
                    return false;
                };
                let s = &mut self.spec;
                (s.line_limit, s.char_limit) = (v[0], v[1]);
                if n == 3 {
                    s.title_limit = v[2];
                }
            }
        }
        true
    }

    /// `.headers on|off|always`: the choice every later mode keeps.
    pub fn headers(&mut self, t: Switch) {
        self.headers_set = true;
        self.spec.titles = t;
        self.spec.title = self.info().title;
    }

    /// Whether titles are shown: `.show`'s `headers:` word.
    pub fn titles_word(&self) -> &'static str {
        match self.spec.titles {
            Switch::Auto | Switch::Off => "off",
            Switch::On => "on",
            Switch::Always => "always",
        }
    }

    /// `--screenwidth N`, as the `-screenwidth` option sets it.
    pub fn screen_width(&mut self, w: i64) {
        self.auto_width = false;
        self.spec.screen_width = w.clamp(0, MAX_WIDTH);
    }

    /// Whether a result needs its column names.
    pub fn wants_names(&self) -> bool {
        self.spec.titles >= Switch::On
            || matches!(
                self.info().style,
                Style::Json | Style::JObject | Style::Line
            )
    }

    /// Whether the mode reports on statements that return no columns:
    /// `count` does.
    pub fn counts(&self) -> bool {
        self.info().style == Style::Count
    }

    /// The settings a result is shown with (`shell_exec`): the screen
    /// width measured and the BLOB encoding settled.
    fn shown(&self) -> Spec {
        let mut s = self.spec.clone();
        if self.auto_width {
            s.screen_width = crate::term::width();
        }
        if s.blob == BlobEnc::Auto {
            s.blob = match s.text {
                TextEnc::Relaxed | TextEnc::Sql => BlobEnc::Sql,
                TextEnc::Json => BlobEnc::Json,
                _ => BlobEnc::Text,
            };
        }
        s
    }

    /// Start writing a result in this mode.
    pub fn emit(&self, names: Vec<Vec<u8>>) -> Emit {
        Emit::new(self.info().style, &self.shown(), names)
    }

    /// How the titles differ from the mode's own (`modeTitleDsply`):
    /// the encoding to name, and the on / off / always to name.
    fn describe_titles(&self, all: bool, out: &mut Vec<u8>) {
        let i = self.info();
        if i.titles == Switch::Auto {
            return;
        }
        let title = match self.spec.title {
            TextEnc::Auto => i.title,
            t => t,
        };
        let titles = match self.spec.titles {
            Switch::Auto => i.titles,
            t => t,
        };
        let shown = titles >= Switch::On;
        let mut v: u64 = 0x0133_0133_1122_0102;
        if title != i.title {
            v >>= 32;
        }
        if titles != i.titles {
            v >>= 16;
        }
        if !shown {
            v >>= 8;
        }
        if !all {
            v >>= 4;
        }
        let always = self.spec.titles == Switch::Always;
        match (v & 3, always) {
            (1, _) => out.extend_from_slice(b" --titles off"),
            (2, false) => out.extend_from_slice(b" --titles on"),
            (2, true) => out.extend_from_slice(b" --titles always"),
            (3, _) => {
                let name = match self.spec.title {
                    TextEnc::Auto | TextEnc::Plain => "plain",
                    t => text_name(t),
                };
                out.extend_from_slice(format!(" --titles {name}").as_bytes());
                if always {
                    out.extend_from_slice(b" --titles always");
                }
            }
            _ => {}
        }
    }

    /// The `.mode` command that sets this mode: with `all`, every
    /// setting, else the ones that differ from its defaults.
    fn describe(&self, once: bool, all: bool) -> Vec<u8> {
        let i = self.info();
        let s = &self.spec;
        let columnar = i.kind == Kind::Columnar;
        let sized = i.kind != Kind::Other;
        let mut out = b".mode ".to_vec();
        if once {
            out.extend_from_slice(b"--once ");
        }
        out.extend_from_slice(i.name.as_bytes());
        let opt = |out: &mut Vec<u8>, name: &str, v: &[u8]| {
            out.extend_from_slice(format!(" --{name} ").as_bytes());
            out.extend_from_slice(v);
        };
        let quoted = |v: &Option<Vec<u8>>| c_string(v.as_deref().unwrap_or(b""));
        let differs = |def: Option<&[u8]>, v: &Option<Vec<u8>>| {
            all || def.is_some_and(|d| v.as_deref().unwrap_or(b"") != d)
        };
        let on_off = |on: bool| if on { b"on".as_slice() } else { b"off" };
        if all || (columnar && !s.align.is_empty()) {
            let a: Vec<u8> = s
                .align
                .iter()
                .map(|a| match a {
                    Align::Auto | Align::Left => b'L',
                    Align::Center => b'C',
                    Align::Right => b'R',
                })
                .collect();
            opt(&mut out, "align", &[b"\"", a.as_slice(), b"\""].concat());
        }
        let bare = s.border == Switch::Off;
        if all || bare != (i.name == "psql") {
            opt(&mut out, "border", on_off(!bare));
        }
        if all || s.blob != BlobEnc::Auto {
            let e = BLOBS.iter().find(|(_, b)| *b == s.blob);
            opt(&mut out, "blob-quote", e.map_or("auto", |e| e.0).as_bytes());
        }
        if differs(i.colsep, &s.colsep) {
            opt(&mut out, "colsep", &quoted(&s.colsep));
        }
        if all || s.esc != Esc::Auto {
            let e = ESCAPES.iter().find(|(_, e)| *e == s.esc);
            opt(&mut out, "escape", e.map_or("auto", |e| e.0).as_bytes());
        }
        for (name, f) in [("fpfmt", &s.fp_fmt), ("ifmt", &s.int_fmt)] {
            if all || f.is_some() {
                opt(&mut out, name, f.as_deref().unwrap_or(b"auto"));
            }
        }
        let limits = (s.line_limit, s.char_limit, s.title_limit);
        if all || (limits.0 > 0 && sized) || limits.1 > 0 || (limits.2 > 0 && sized) {
            let text = match limits {
                (0, 0, 0) => "off".to_string(),
                LIMITS_ON => "on".to_string(),
                (l, c, t) => format!("{l},{c},{t}"),
            };
            opt(&mut out, "limits", text.as_bytes());
        }
        if all {
            opt(
                &mut out,
                "multiinsert",
                (s.multi_insert as u32).to_string().as_bytes(),
            );
        }
        if differs(i.null, &s.null) {
            opt(&mut out, "null", &quoted(&s.null));
        }
        let plain = |t: TextEnc| matches!(t, TextEnc::Auto | TextEnc::Plain);
        if all || (i.text != s.text && !(plain(i.text) && plain(s.text))) {
            opt(&mut out, "quote", text_name(s.text).as_bytes());
        }
        let counted = s.row_count == Switch::On;
        if all || counted != (i.name == "psql") {
            opt(&mut out, "rowcount", on_off(counted));
        }
        if differs(i.rowsep, &s.rowsep) {
            opt(&mut out, "rowsep", &quoted(&s.rowsep));
        }
        if all || (sized && (s.screen_width > 0 || self.auto_width)) {
            let w = if self.auto_width {
                "auto".to_string()
            } else {
                s.screen_width.to_string()
            };
            opt(&mut out, "sw", w.as_bytes());
        }
        if all || i.style == Style::Insert {
            opt(&mut out, "tablename", &quoted(&s.table));
        }
        if all || s.text_jsonb != Switch::Auto {
            opt(&mut out, "textjsonb", on_off(s.text_jsonb == Switch::On));
        }
        self.describe_titles(all, &mut out);
        if !s.widths.is_empty() && (all || columnar) {
            let w: Vec<String> = s.widths.iter().map(i64::to_string).collect();
            opt(&mut out, "widths", w.join(",").as_bytes());
        } else if all {
            opt(&mut out, "widths", b"\"\"");
        }
        if all || (sized && s.word_wrap != Switch::Auto) {
            if all {
                opt(&mut out, "wordwrap", on_off(s.word_wrap == Switch::On));
            }
            if s.wrap != 0 {
                opt(&mut out, "wrap", s.wrap.to_string().as_bytes());
            }
            if !all {
                out.extend_from_slice(b" --ww");
            }
        }
        out.push(b'\n');
        out
    }
}

/// `--limits`' `L,C[,T]`, as C's `sscanf("%d,%d,%d")` reads it: two or
/// three integers of 0 or more, whatever follows them ignored.
fn scan_ints(arg: &str) -> Option<([i64; 3], usize)> {
    let mut v = [0; 3];
    let mut z = arg;
    let mut n = 0;
    while n < 3 {
        z = z.trim_start();
        let digits = z.strip_prefix(['-', '+']).unwrap_or(z);
        let len = digits.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            break;
        }
        let end = z.len() - digits.len() + len;
        v[n] = i64::from(z[..end].parse::<i32>().unwrap_or(-1));
        n += 1;
        let Some(rest) = z[end..].strip_prefix(',') else {
            break;
        };
        z = rest;
    }
    (n >= 2 && v.iter().all(|v| *v >= 0)).then_some((v, n))
}

impl Mode {
    /// `.tables`, `.indexes`: names laid out as this mode changed to
    /// `split` lays out a column.
    pub fn grid(&self, title: &[u8], names: Vec<Vec<u8>>, out: &mut dyn Write) {
        let mut m = self.clone();
        m.set("split");
        m.column(title, names, out);
    }

    /// `.schema`, `.fullschema`: the texts one after another, `end`
    /// after each, with this mode's escapes and row count.
    pub fn texts(&self, texts: Vec<Vec<u8>>, end: &[u8], out: &mut dyn Write) {
        let mut m = self.clone();
        m.layout("list");
        m.spec.titles = Switch::Off;
        m.spec.text = TextEnc::Plain;
        m.spec.char_limit = 0;
        m.spec.rowsep = Some(end.to_vec());
        m.column(b"", texts, out);
    }

    fn column(&self, title: &[u8], texts: Vec<Vec<u8>>, out: &mut dyn Write) {
        let mut e = self.emit(vec![title.to_vec()]);
        for t in texts {
            e.row(&[Val::Text(t)], out);
        }
        e.finish(out);
    }

    /// `.dump`: a table's rows as INSERTs into `into`.
    pub fn dump(&self, into: Vec<u8>) -> Emit {
        let mut m = self.clone();
        m.layout("insert");
        m.spec.titles = Switch::Off;
        m.spec.text = TextEnc::Sql;
        m.spec.blob = BlobEnc::Sql;
        m.spec.char_limit = 0;
        let mut e = m.emit(vec![Vec::new()]);
        e.into = Some(into);
        e
    }
}

const BLOBS: [(&str, BlobEnc); 7] = [
    ("auto", BlobEnc::Auto),
    ("text", BlobEnc::Text),
    ("sql", BlobEnc::Sql),
    ("hex", BlobEnc::Hex),
    ("tcl", BlobEnc::Tcl),
    ("json", BlobEnc::Json),
    ("size", BlobEnc::Size),
];

/// The `--escape` styles.
pub const ESCAPES: [(&str, Esc); 4] = [
    ("auto", Esc::Auto),
    ("off", Esc::Off),
    ("ascii", Esc::Ascii),
    ("symbol", Esc::Symbol),
];

const TEXTS: [(&str, TextEnc); 7] = [
    ("off", TextEnc::Plain),
    ("sql", TextEnc::Sql),
    ("csv", TextEnc::Csv),
    ("html", TextEnc::Html),
    ("tcl", TextEnc::Tcl),
    ("json", TextEnc::Json),
    ("relaxed", TextEnc::Relaxed),
];

fn text_name(t: TextEnc) -> &'static str {
    TEXTS.iter().find(|(_, e)| *e == t).map_or("off", |e| e.0)
}

fn pick<T: Copy>(choices: &[(&str, T)], arg: &str) -> Option<T> {
    choices.iter().find(|(n, _)| *n == arg).map(|(_, v)| *v)
}

/// The mode in effect, the ones saved with `--tag` and the ones to go
/// back to.
#[derive(Debug, Clone)]
pub struct Modes {
    pub now: Mode,
    saved: Vec<(String, Mode)>,
    stack: Vec<Mode>,
    /// `--once`: the mode ends with the next SQL.
    once: bool,
}

impl Modes {
    pub fn new(tty: bool) -> Modes {
        Modes {
            now: Mode::new(tty),
            saved: Vec::new(),
            stack: Vec::new(),
            once: false,
        }
    }

    pub fn push(&mut self) {
        self.stack.push(self.now.clone());
    }

    pub fn pop(&mut self) {
        if let Some(m) = self.stack.pop() {
            self.now = m;
        }
    }

    /// The end of the SQL after a `--once`: back to the mode before.
    pub fn sql_done(&mut self) {
        if std::mem::take(&mut self.once) {
            self.pop();
        }
    }

    fn find(&self, name: &str) -> Option<Named> {
        if let Some(i) = BUILTIN.iter().position(|i| i.name == name) {
            return Some(Named::Builtin(i));
        }
        if let Some(i) = self.saved.iter().position(|(n, _)| n == name) {
            return Some(Named::Saved(i));
        }
        match name {
            "batch" => Some(Named::Batch),
            "tty" => Some(Named::Tty),
            _ => None,
        }
    }

    fn change(&mut self, to: Named) {
        match to {
            Named::Builtin(i) => self.now.set_base(i),
            Named::Saved(i) => self.now = self.saved[i].1.clone(),
            Named::Batch | Named::Tty => {
                let old = &self.now;
                self.now = Mode {
                    headers_set: old.headers_set,
                    echo: old.echo,
                    explain: old.explain,
                    ..Mode::new(to == Named::Tty)
                };
            }
        }
    }

    /// The names `.mode --list` prints.
    fn list(&self) -> String {
        let mut out = "available modes:".to_string();
        let builtin = BUILTIN.iter().map(|i| i.name).filter(|n| *n != "www");
        let saved = self.saved.iter().map(|(n, _)| n.as_str());
        for n in builtin.chain(saved).chain(["batch", "tty"]) {
            out.push(' ');
            out.push_str(n);
        }
        out.push('\n');
        out
    }

    /// `.mode ARGS` (`dotCmdMode`), `args[0]` the command: each option
    /// in turn, those before a bad one kept; then the mode described if
    /// nothing asked for a change.
    pub fn command(&mut self, args: &Args, out: &mut dyn Write) -> Result<(), ArgError> {
        let mut named = false;
        let mut changed = false;
        let mut all = false;
        let mut i = 1;
        while i < args.len() {
            let at = i;
            let Some(arg) = args.get(i) else { break };
            let option = arg
                .strip_prefix('-')
                .map(|a| a.strip_prefix('-').unwrap_or(a));
            i += 1;
            let Some(option) = option else {
                let found = if named { None } else { self.find(arg) };
                match found {
                    Some(m) if arg != "www" => {
                        named = true;
                        changed = true;
                        self.change(m);
                        if args.get(i).is_some_and(|a| !a.starts_with('-')) {
                            self.now.spec.table = Some(args.bytes(i).to_vec());
                            i += 1;
                        }
                        continue;
                    }
                    _ => {
                        let brief = if named {
                            "bad argument"
                        } else {
                            "unknown mode"
                        };
                        return Err(ArgError::with(
                            at,
                            brief,
                            "Use \".help .mode\" for more info",
                        ));
                    }
                }
            };
            match option {
                "list" => {
                    let _ = out.write_all(self.list().as_bytes());
                    changed = true;
                }
                "once" => {
                    self.push();
                    self.once = true;
                }
                "noquote" => {
                    self.now.spec.text = TextEnc::Plain;
                    self.now.spec.blob = BlobEnc::Auto;
                    changed = true;
                }
                "reset" => {
                    let (base, explain) = (self.now.base, self.now.explain);
                    self.now = Mode {
                        spec: Spec::default(),
                        explain,
                        ..Mode::new(false)
                    };
                    self.now.set_base(base);
                }
                "ww" => {
                    self.now.spec.word_wrap = Switch::On;
                    changed = true;
                }
                "v" | "verbose" => all = true,
                "quote" => {
                    // A following word is the encoding, unless it is
                    // the mode still to be named.
                    let next = args.get(i).filter(|a| {
                        !a.starts_with('-') && (named || *a == "off" || self.find(a).is_none())
                    });
                    match next {
                        Some(a) => {
                            self.quote(a, i)?;
                            i += 1;
                        }
                        None => self.quote("on", i)?,
                    }
                    changed = true;
                }
                _ => {
                    self.valued(option, at, args)?;
                    i += 1;
                    changed = true;
                }
            }
        }
        if !changed || all {
            let _ = out.write_all(&self.now.describe(self.once, all));
        }
        Ok(())
    }

    /// `--quote WORD`.
    fn quote(&mut self, word: &str, at: usize) -> Result<(), ArgError> {
        let s = &mut self.now.spec;
        s.text = match word {
            "no" | "0" | "off" => TextEnc::Plain,
            "yes" | "1" | "on" => {
                s.null = Some(b"NULL".to_vec());
                TextEnc::Sql
            }
            w => pick(&TEXTS, w).ok_or_else(|| {
                let names = ["off", "on", "sql", "csv", "html", "tcl", "json", "relaxed"];
                ArgError::with(at, "unknown", should_be(&names))
            })?,
        };
        Ok(())
    }

    /// An option that takes a value; `at` is the option's index.
    fn valued(&mut self, option: &str, at: usize, args: &Args) -> Result<(), ArgError> {
        const VALUED: [&str; 26] = [
            "align",
            "blob",
            "blob-quote",
            "border",
            "charlimit",
            "linelimit",
            "titlelimit",
            "multiinsert",
            "tablename",
            "rowsep",
            "colsep",
            "null",
            "escape",
            "limits",
            "ifmt",
            "fpfmt",
            "rowcount",
            "screenwidth",
            "sw",
            "tag",
            "textjsonb",
            "titles",
            "title",
            "widths",
            "width",
            "wrap",
        ];
        if !VALUED.contains(&option) && option != "wordwrap" {
            return Err(ArgError::with(
                at,
                "bad option",
                "Use \".help .mode\" for more info",
            ));
        }
        let Some(value) = args.get(at + 1) else {
            return Err(ArgError::missing(at));
        };
        let here = at + 1;
        let int = integer_value;
        let bool = |v: &str| Switch::of(boolean_value(v));
        let text = || Some(args.bytes(here).to_vec());
        let format = |want: Conversion, what: &str| match value {
            "" | "auto" => Ok(None),
            f if conversion(f.as_bytes()) == Some(want) => Ok(Some(f.as_bytes().to_vec())),
            _ => Err(ArgError::new(here, &format!("not a valid {what} format"))),
        };
        let base = self.now.info();
        let s = &mut self.now.spec;
        match option {
            "align" => {
                s.align = value
                    .bytes()
                    .map(|c| match c {
                        b'l' | b'L' => Align::Left,
                        b'c' | b'C' => Align::Center,
                        b'r' | b'R' => Align::Right,
                        _ => Align::Auto,
                    })
                    .collect();
                if s.align.contains(&Align::Auto) {
                    return Err(ArgError::with(
                        here,
                        "bad alignment string",
                        "Should contain only characters L, C, and R.",
                    ));
                }
            }
            "blob" | "blob-quote" => {
                if let Some(b) = pick(&BLOBS, value) {
                    s.blob = b;
                }
            }
            "border" => match value {
                "auto" => s.border = Switch::Auto,
                "off" => s.border = Switch::Off,
                "on" => s.border = Switch::On,
                _ => {}
            },
            "charlimit" => s.char_limit = int(value),
            "linelimit" => s.line_limit = int(value),
            "titlelimit" => s.title_limit = int(value),
            "multiinsert" => s.multi_insert = int(value),
            "tablename" => s.table = text(),
            "rowsep" => s.rowsep = text(),
            "colsep" => s.colsep = text(),
            "null" => s.null = text(),
            "escape" => {
                s.esc = pick(&ESCAPES, value).ok_or_else(|| {
                    let names = ESCAPES.map(|e| e.0);
                    ArgError::with(here, "unknown escape type", should_be(&names))
                })?;
            }
            "limits" => {
                if !self.now.limits(value) {
                    return Err(ArgError::with(
                        here,
                        "bad argument",
                        "Should be \"on\" or \"off\" or \"L,C,T\" where L, C, and T are \
                         unsigned integers",
                    ));
                }
            }
            "ifmt" => s.int_fmt = format(Conversion::Int, "integer")?,
            "fpfmt" => s.fp_fmt = format(Conversion::Float, "floating-point")?,
            "rowcount" => s.row_count = bool(value),
            "screenwidth" | "sw" => match value {
                "off" => self.now.screen_width(0),
                "auto" => self.now.auto_width = true,
                v => self.now.screen_width(int(v)),
            },
            "tag" => {
                if self.find(value).is_some() {
                    return Err(ArgError::new(here, "mode already exists"));
                }
                if self.saved.len() >= MAX_SAVED {
                    return Err(ArgError::new(at, "cannot add more modes"));
                }
                self.saved.push((value.to_string(), self.now.clone()));
            }
            "textjsonb" => s.text_jsonb = bool(value),
            "titles" | "title" => {
                self.now.headers_set = false;
                match value {
                    "off" => s.titles = Switch::Off,
                    "on" => s.titles = Switch::On,
                    "always" => s.titles = Switch::Always,
                    "auto" => (s.title, s.titles) = (base.title, base.titles),
                    v => {
                        s.title = match v {
                            "plain" => TextEnc::Plain,
                            "off" | "relaxed" => TextEnc::Auto,
                            v => pick(&TEXTS, v).unwrap_or_default(),
                        };
                        if s.title == TextEnc::Auto {
                            s.title = base.title;
                            let names = [
                                "off", "on", "always", "auto", "plain", "sql", "csv", "html",
                                "tcl", "json",
                            ];
                            return Err(ArgError::with(
                                here,
                                "bad --titles value",
                                should_be(&names),
                            ));
                        }
                        if s.titles == Switch::Off {
                            s.titles = Switch::Always;
                        }
                    }
                }
            }
            "widths" | "width" => s.widths = widths(value, here)?,
            "wrap" => s.wrap = int(value).clamp(-MAX_WIDTH, MAX_WIDTH),
            _ => s.word_wrap = bool(value),
        }
        Ok(())
    }
}

/// `--widths N,N,...`: the errors point past the argument, as the
/// pin's do.
fn widths(value: &str, at: usize) -> Result<Vec<i64>, ArgError> {
    let mut out = Vec::new();
    let mut z = value.trim_start();
    while !z.is_empty() {
        let digits = z.strip_prefix('-').unwrap_or(z);
        let len = digits.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return Err(ArgError::with(
                at + 1,
                "syntax error",
                "should be a comma-separated list if integers",
            ));
        }
        let w = digits[..len].parse::<i64>().unwrap_or(i64::MAX);
        if w > MAX_WIDTH {
            return Err(ArgError::with(
                at + 1,
                "width too big",
                format!("Maximum column width is {MAX_WIDTH}"),
            ));
        }
        out.push(if digits.len() < z.len() { -w } else { w });
        z = &digits[len..];
        z = z.strip_prefix(',').unwrap_or(z).trim_start();
    }
    Ok(out)
}
