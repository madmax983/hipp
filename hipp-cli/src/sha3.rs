//! SHA3 as the pin's shell hashes with it: `.sha3sum` and `.selftest`
//! (`ext/misc/shathree.c` and `do_meta_command` of SQLite 3.54.1;
//! v0.17, #65).

use std::io::Write;

use crate::args::{Args, Fault, fail, option_name};
use crate::db::{Db, DbError, quoted, text};
use crate::err;
use crate::render::Val;
use crate::shell::Shell;

/// The round constants of Keccak-f\[1600\].
const ROUNDS: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

/// Each lane's rotation in the order the pi step visits them, and where
/// it goes.
const ROTATIONS: [(usize, u32); 24] = [
    (10, 1),
    (7, 3),
    (11, 6),
    (17, 10),
    (18, 15),
    (3, 21),
    (5, 28),
    (16, 36),
    (8, 45),
    (21, 55),
    (24, 2),
    (4, 14),
    (15, 27),
    (23, 41),
    (19, 56),
    (13, 8),
    (12, 25),
    (2, 43),
    (20, 62),
    (14, 18),
    (22, 39),
    (9, 61),
    (6, 20),
    (1, 44),
];

/// A SHA3 hash being computed.
struct Sha3 {
    lanes: [u64; 25],
    /// Bytes taken into the block so far, and the block's size.
    loaded: usize,
    rate: usize,
    /// The hash's size in bytes.
    size: usize,
}

impl Sha3 {
    /// `bits` is 224, 256, 384 or 512.
    fn new(bits: usize) -> Sha3 {
        Sha3 {
            lanes: [0; 25],
            loaded: 0,
            rate: 200 - bits / 4,
            size: bits / 8,
        }
    }

    fn permute(&mut self) {
        let a = &mut self.lanes;
        for round in ROUNDS {
            let c: [u64; 5] = std::array::from_fn(|x| (0..5).fold(0, |v, y| v ^ a[x + 5 * y]));
            for (i, lane) in a.iter_mut().enumerate() {
                let x = i % 5;
                *lane ^= c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            }
            let mut carried = a[1];
            for (to, by) in ROTATIONS {
                carried = std::mem::replace(&mut a[to], carried.rotate_left(by));
            }
            for row in a.chunks_exact_mut(5) {
                let r: [u64; 5] = std::array::from_fn(|x| row[x]);
                for x in 0..5 {
                    row[x] = r[x] ^ (!r[(x + 1) % 5] & r[(x + 2) % 5]);
                }
            }
            a[0] ^= round;
        }
    }

    fn flip(&mut self, at: usize, byte: u8) {
        self.lanes[at / 8] ^= u64::from(byte) << (8 * (at % 8));
    }

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.flip(self.loaded, b);
            self.loaded += 1;
            if self.loaded == self.rate {
                self.permute();
                self.loaded = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.flip(self.loaded, 0x06);
        self.flip(self.rate - 1, 0x80);
        self.permute();
        let bytes = self.lanes.iter().flat_map(|l| l.to_le_bytes());
        bytes.take(self.size).collect()
    }

    /// A value as `sha3_query` reads it.
    fn value(&mut self, v: &Val) {
        match v {
            Val::Null => self.update(b"N"),
            Val::Int(i) => {
                self.update(b"I");
                self.update(&i.to_be_bytes());
            }
            Val::Real(r) => {
                self.update(b"F");
                self.update(&r.to_bits().to_be_bytes());
            }
            Val::Text(t) => {
                self.update(format!("T{}:", t.len()).as_bytes());
                self.update(t);
            }
            Val::Blob(b) => {
                self.update(format!("B{}:", b.len()).as_bytes());
                self.update(b);
            }
        }
    }
}

/// `sha3_query(sql, bits)`: a hash of statements and all their rows.
fn query(db: &mut Db, sql: &str, bits: usize) -> Result<Vec<u8>, DbError> {
    let mut hash = Sha3::new(bits);
    let mut rest = sql;
    for s in crate::split_statements(sql) {
        // (The statement's own text: with the blanks before it and its
        // `;`, as `sqlite3_sql` keeps it.)
        let end = rest.find(s.as_str()).map_or(0, |i| i + s.len());
        let end = end + usize::from(rest[end..].starts_with(';') && !s.ends_with(';'));
        let text = &rest[..end];
        rest = &rest[end..];
        if crate::no_sql(&s) {
            continue;
        }
        hash.update(format!("S{}:", text.len()).as_bytes());
        hash.update(text.as_bytes());
        db.each(text.trim_start(), &[], &mut |row| {
            hash.update(b"R");
            for v in &row {
                hash.value(v);
            }
            true
        })?;
    }
    Ok(hash.finish())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The query of one of `SELECT hex(sha3_query('SQL',BITS))`: the checks
/// `.selftest --init` writes, whose function only the shell has.
fn hash_check(sql: &str) -> Option<(String, usize)> {
    let q = sql.strip_prefix("SELECT hex(sha3_query('")?;
    let (q, bits) = q.strip_suffix("))")?.rsplit_once("',")?;
    let bits = bits.parse().ok()?;
    let one = !q.replace("''", "").contains('\'');
    (one && [224, 256, 384, 512].contains(&bits)).then(|| (q.replace("''", "'"), bits))
}

fn column(row: &[Val], i: usize) -> Option<String> {
    match row.get(i)? {
        Val::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        Val::Int(n) => Some(n.to_string()),
        _ => None,
    }
}

impl Shell {
    /// `.sha3sum ?OPTIONS? ?LIKE-PATTERN?`: a hash of what the database
    /// holds, or of each table the pattern matches.
    pub fn sha3sum(&mut self, args: &Args) -> Result<(), Fault> {
        self.need_db()?;
        let (mut schema, mut debug, mut bits) = (false, false, 224);
        let mut pattern: Option<&str> = None;
        for z in &args.words()[1..] {
            match option_name(z) {
                Some("schema") => schema = true,
                Some("debug") => debug = true,
                Some("sha3-224") => bits = 224,
                Some("sha3-256") => bits = 256,
                Some("sha3-384") => bits = 384,
                Some("sha3-512") => bits = 512,
                Some(_) => {
                    let name = args.get(0).unwrap_or("");
                    err!("Unknown option \"{z}\" on \"{name}\"");
                    let help = crate::help::help(Some(name));
                    let _ = self.io.out.write_all(help.as_bytes());
                    return Err(Fault::Said);
                }
                None if pattern.is_some() => {
                    return fail("Usage: .sha3sum ?OPTIONS? ?LIKE-PATTERN?");
                }
                None => {
                    pattern = Some(z);
                    schema |= crate::help::like_esc(b"sqlite\\_%", z.as_bytes(), Some(b'\\'));
                }
            }
        }
        let which = if schema {
            " UNION ALL SELECT 'sqlite_schema'"
        } else {
            " AND name NOT LIKE 'sqlite__%' ESCAPE '_'"
        };
        let names = format!(
            "SELECT lower(name) as tname FROM sqlite_schema WHERE type='table' \
             AND coalesce(rootpage,0)>1{which} ORDER BY 1 collate nocase"
        );
        let rows = self.need_db()?.rows(&names, &[]).unwrap_or_default();
        let mut queries: Vec<(String, String)> = Vec::new();
        let mut pending = String::new();
        for row in rows {
            let Some(table) = column(&row, 0) else {
                continue;
            };
            if pattern.is_some_and(|p| !crate::help::like(p.as_bytes(), table.as_bytes())) {
                continue;
            }
            match table.as_str() {
                "sqlite_schema" => pending
                    .push_str("SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY name;"),
                "sqlite_sequence" => {
                    pending.push_str("SELECT name,seq FROM sqlite_sequence ORDER BY name;");
                }
                "sqlite_stat1" => {
                    pending.push_str("SELECT tbl,idx,stat FROM sqlite_stat1 ORDER BY tbl,idx;");
                }
                "sqlite_stat4" => {
                    pending.push_str("SELECT * FROM sqlite_stat4 ORDER BY tbl, idx, rowid;\n")
                }
                t if t.starts_with("sqlite_") => {}
                t => pending.push_str(&format!("SELECT * FROM {} NOT INDEXED;", quoted(t))),
            }
            queries.push((std::mem::take(&mut pending), table));
        }
        if debug {
            self.show_sha3_sql(&queries, pattern.is_some(), bits);
        } else {
            self.show_sha3(&queries, pattern.is_some(), bits)?;
        }
        self.check_texts(pattern, debug)
    }

    /// `--debug`: the statement the pin computes the hashes with.
    fn show_sha3_sql(&mut self, queries: &[(String, String)], separate: bool, bits: usize) {
        let values: Vec<String> = queries
            .iter()
            .map(|(q, t)| format!("({},{})", sql_text(q), sql_text(t)))
            .collect();
        let values = if values.is_empty() {
            "))".to_string()
        } else {
            format!("VALUES{})", values.join(","))
        };
        let select = if separate {
            format!("lower(hex(sha3_query(a,{bits}))) AS hash, b AS label")
        } else {
            format!("lower(hex(sha3_query(group_concat(a,''),{bits}))) AS hash")
        };
        let _ = writeln!(
            self.io.out,
            "WITH [sha3sum$query](a,b) AS({values} SELECT {select}   FROM [sha3sum$query]"
        );
    }

    fn show_sha3(
        &mut self,
        queries: &[(String, String)],
        separate: bool,
        bits: usize,
    ) -> Result<(), Fault> {
        // (Without a table the pin's statement does not parse, and
        // nothing is said of it.)
        if queries.is_empty() {
            return Ok(());
        }
        let db = self.need_db()?;
        let mut rows = Vec::new();
        if separate {
            for (sql, table) in queries {
                match query(db, sql, bits) {
                    Ok(h) => rows.push(vec![text(&hex(&h)), text(table)]),
                    Err(e) => return fail(format_args!("Error: {}", e.message)),
                }
            }
        } else {
            let sql: String = queries.iter().map(|q| q.0.as_str()).collect();
            match query(db, &sql, bits) {
                Ok(h) => rows.push(vec![text(&hex(&h))]),
                Err(e) => return fail(format_args!("Error: {}", e.message)),
            }
        }
        let names = [&b"hash"[..], b"label"];
        let names = names.iter().take(1 + usize::from(separate));
        let mut emit = self.io.modes.now.emit(names.map(|n| n.to_vec()).collect());
        for r in &rows {
            emit.row(r, &mut self.io.out);
        }
        emit.finish(&mut self.io.out);
        Ok(())
    }

    /// The pin's check for texts that are not what their bytes read back
    /// as (of a UTF-16 database), which the hash cannot tell apart.
    fn check_texts(&mut self, pattern: Option<&str>, debug: bool) -> Result<(), Fault> {
        let like = if pattern.is_some() {
            " AND name LIKE $tspec"
        } else {
            ""
        };
        let tables = format!(
            "SELECT lower(name) as tname FROM sqlite_schema\n\
             WHERE type='table' AND coalesce(rootpage,0)>1\n\
             AND name NOT LIKE 'sqlite__%' ESCAPE '_'{like}\n\
             ORDER BY 1 collate nocase"
        );
        let make = format!(
            "with tabcols as materialized(\nselect tname, cname\nfrom (\
             \u{20}select printf('\"%w\"',ss.tname) as tname,\
             \u{20}printf('\"%w\"',ti.name) as cname\n\
             \u{20}from ({tables}) ss\n inner join pragma_table_info(tname) ti))\n\
             select 'SELECT total(bad_text_count) AS bad_text_count\n\
             FROM ('||group_concat(query, ' UNION ALL ')||')' as btc_query\n\
             \u{20}from (select 'SELECT COUNT(*) AS bad_text_count\n\
             FROM '||tname||' WHERE '\n\
             ||group_concat('CAST(CAST('||cname||' AS BLOB) AS TEXT)<>'||cname\n\
             || ' AND typeof('||cname||')=''text'' ',\n\
             ' OR ') as query, tname from tabcols group by tname)"
        );
        if debug {
            let _ = writeln!(self.io.out, "{make}");
        }
        // (That query joins a pragma to a column, which hipp does not:
        // its steps are taken apart here.)
        let params: Vec<Val> = pattern.map(text).into_iter().collect();
        let db = self.need_db()?;
        let mut checks: Vec<(String, String)> = Vec::new();
        for t in db.rows(&tables, &params).unwrap_or_default() {
            let Some(table) = column(&t, 0) else { continue };
            let columns = db.rows("SELECT name FROM pragma_table_info(?1)", &[text(&table)]);
            let each: Vec<String> = columns
                .unwrap_or_default()
                .iter()
                .filter_map(|c| {
                    let c = quoted(&column(c, 0)?);
                    Some(format!(
                        "CAST(CAST({c} AS BLOB) AS TEXT)<>{c} AND typeof({c})='text' "
                    ))
                })
                .collect();
            let table = quoted(&table);
            let sql = format!(
                "SELECT COUNT(*) AS bad_text_count\nFROM {table} WHERE {}",
                each.join(" OR ")
            );
            checks.push((table, sql));
        }
        checks.sort();
        let checks: Vec<String> = checks.into_iter().map(|c| c.1).collect();
        // (No table, no query: the pin fails there.)
        let check = (!checks.is_empty()).then(|| {
            format!(
                "SELECT total(bad_text_count) AS bad_text_count\nFROM ({})",
                checks.join(" UNION ALL ")
            )
        });
        let count = check.as_ref().and_then(|sql| db.rows(sql, &[]).ok());
        if debug {
            let _ = writeln!(self.io.out, "{}", check.unwrap_or_default());
        }
        let Some(count) = count else {
            return fail(".sha3sum failed.");
        };
        if let Some(Val::Real(n)) = count.first().and_then(|r| r.first())
            && *n > 0.0
        {
            let s = if *n > 1.0 { "s" } else { "" };
            err!("Digest includes {n:.0} invalidly encoded text field{s}.");
        }
        Ok(())
    }

    /// `.selftest ?--init? ?-v?`: the checks in the database's
    /// `selftest` table (made by `--init`), then an integrity check.
    pub fn selftest(&mut self, args: &Args) -> Result<(), Fault> {
        self.need_db()?;
        let (mut init, mut verbose) = (false, false);
        for z in &args.words()[1..] {
            match option_name(z) {
                Some("init") => init = true,
                Some("v") => verbose = true,
                _ => {
                    let name = args.get(0).unwrap_or("");
                    return fail(format_args!(
                        "Unknown option \"{z}\" on \"{name}\"\nShould be one of: --init -v"
                    ));
                }
            }
        }
        let db = self.need_db()?;
        if init && let Err(e) = selftest_init(db) {
            err!("SELFTEST initialization failure: {}", e.message);
        }
        let exists = "SELECT count(*) FROM pragma_table_info('selftest','main')";
        let own = init || db.int(exists, &[]) > 0;
        let (mut errors, mut tests, mut failed) = (0, 0, false);
        let sources = [
            own.then_some("SELECT tno,op,cmd,ans FROM selftest ORDER BY tno"),
            Some(
                "VALUES(0,'memo','Missing SELFTEST table - default checks only',''),\
                 (1,'run','PRAGMA integrity_check','ok')",
            ),
        ];
        for sql in sources.into_iter().flatten() {
            let Ok(rows) = self.need_db()?.rows(sql, &[]) else {
                return fail("Error querying the selftest table");
            };
            // (A row read resets the loop, so the default checks run only
            // when the table has none.)
            let mut any = false;
            for row in rows {
                let (Some(op), Some(cmd), Some(answer)) =
                    (column(&row, 1), column(&row, 2), column(&row, 3))
                else {
                    continue;
                };
                any = true;
                let n = match row.first() {
                    Some(Val::Int(n)) => *n,
                    _ => 0,
                };
                if verbose {
                    self.io.out.console(&format!("{n}: {op} {cmd}\n"));
                }
                match op.as_str() {
                    "memo" => {
                        let _ = writeln!(self.io.out, "{cmd}");
                    }
                    "run" => {
                        tests += 1;
                        let (got, error) = self.selftest_run(&cmd)?;
                        let out = &mut self.io.out;
                        if verbose {
                            let _ = writeln!(out, "Result: {got}");
                        }
                        if let Some(e) = error {
                            errors += 1;
                            failed = true;
                            let _ = writeln!(out, "{n}: error-code-1: {}", e.message);
                        } else {
                            failed = got != answer;
                            if failed {
                                errors += 1;
                                let _ = writeln!(out, "{n}: Expected: [{answer}]");
                                let _ = writeln!(out, "{n}:      Got: [{got}]");
                            }
                        }
                    }
                    _ => {
                        err!("Unknown operation \"{op}\" on selftest line {n}");
                        failed = true;
                        break;
                    }
                }
            }
            if any {
                break;
            }
        }
        let _ = writeln!(self.io.out, "{errors} errors out of {tests} tests");
        if failed {
            return Err(Fault::Said);
        }
        Ok(())
    }

    /// What a check's statements return, values joined with `,` and rows
    /// with `|`, and the error that ended them.
    fn selftest_run(&mut self, cmd: &str) -> Result<(String, Option<DbError>), Fault> {
        let db = self.need_db()?;
        if let Some((sql, bits)) = hash_check(cmd) {
            return Ok(match query(db, &sql, bits) {
                Ok(h) => (hex(&h).to_ascii_uppercase(), None),
                Err(e) => (String::new(), Some(e)),
            });
        }
        let mut got: Vec<u8> = Vec::new();
        for s in crate::split_statements(cmd) {
            if crate::no_sql(&s) {
                continue;
            }
            let ran = db.each(&s, &[], &mut |row| {
                if !got.is_empty() {
                    got.push(b'|');
                }
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        got.push(b',');
                    }
                    got.extend_from_slice(&v.text());
                }
                true
            });
            if let Err(e) = ran {
                return Ok((String::from_utf8_lossy(&got).into_owned(), Some(e)));
            }
        }
        Ok((String::from_utf8_lossy(&got).into_owned(), None))
    }
}

/// `.selftest --init`: the `selftest` table, and in it a hash of the
/// schema and of each table's rows.
fn selftest_init(db: &mut Db) -> Result<(), DbError> {
    db.exec("SAVEPOINT selftest_init")?;
    let done = (|| {
        db.exec(
            "CREATE TABLE IF NOT EXISTS selftest(\n  tno INTEGER PRIMARY KEY,\n  op TEXT,\n  \
             cmd TEXT,\n  ans TEXT\n)",
        )?;
        let mut n = db.int(
            "SELECT coalesce((SELECT (max(tno)+100)/10 FROM selftest),10)",
            &[],
        );
        let mut add = |db: &mut Db, op: &str, cmd: &str, answer: Option<&str>| {
            let row = [
                Val::Int(n * 10),
                text(op),
                text(cmd),
                answer.map_or(Val::Null, text),
            ];
            n += 1;
            let sql = "INSERT INTO selftest(tno,op,cmd,ans) VALUES(?1,?2,?3,?4)";
            db.each(sql, &row, &mut |_| true).map(|_| ())
        };
        let tables = db.rows(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name<>'selftest' \
             AND coalesce(rootpage,0)>0 ORDER BY name",
            &[],
        )?;
        let mut queries =
            vec!["SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY 2".to_string()];
        queries.extend(
            tables
                .iter()
                .filter_map(|r| column(r, 0))
                .map(|t| format!("SELECT * FROM {} NOT INDEXED", quoted(&t))),
        );
        add(db, "memo", "Tests generated by --init", None)?;
        for q in queries {
            let answer = hex(&query(db, &q, 224)?).to_ascii_uppercase();
            let cmd = format!("SELECT hex(sha3_query({},224))", sql_text(&q));
            add(db, "run", &cmd, Some(&answer))?;
        }
        add(db, "run", "PRAGMA integrity_check", Some("ok"))
    })();
    let released = db.exec("RELEASE selftest_init");
    done.and(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha3(bits: usize, text: &[u8]) -> String {
        let mut h = Sha3::new(bits);
        h.update(text);
        hex(&h.finish())
    }

    /// FIPS 202's examples.
    #[test]
    fn known_hashes() {
        assert_eq!(
            sha3(224, b""),
            "6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7"
        );
        assert_eq!(
            sha3(256, b"abc"),
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        // (One byte short of a block: both padding bytes are one.)
        assert_eq!(sha3(512, &[0xa3; 71]).len(), 128);
    }

    #[test]
    fn only_a_lone_hash_check_is_one() {
        assert_eq!(
            hash_check("SELECT hex(sha3_query('SELECT ''a''',224))"),
            Some(("SELECT 'a'".to_string(), 224))
        );
        assert_eq!(hash_check("SELECT hex(sha3_query('a','b',224))"), None);
        assert_eq!(hash_check("SELECT hex(sha3_query('a',225))"), None);
    }
}
