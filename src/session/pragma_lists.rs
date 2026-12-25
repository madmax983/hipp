//! The introspection lists (v0.17, `pragma_lists`): `PRAGMA
//! compile_options`, `function_list`, `module_list` and
//! `pragma_list`.
//!
//! `function_list` keeps the pin's own rows, in its order (its
//! built-in function hash, then its connection's function hash), for
//! the functions this build defines (`query::builtin_known`):
//! hipp's functions answer as the pin's do, so their rows are the
//! pin's. `module_list` is this build's virtual-table modules in the
//! pin's order (the eponymous `json_each` / `json_tree` and `pragma_*`
//! modules, which the pin registers only once used, are not listed).
//! `compile_options` describes hipp's build in the pin's option names
//! (sorted, as the pin's list is): it says what hipp does, not what
//! the pin was compiled with. `pragma_list` is the pragmas this build
//! answers, in the pin's (alphabetical) order.

use super::*;

/// The pin's `PRAGMA function_list` rows, in its order (SQLite 3.53.1's
/// list, probed; the pin adds no row for a function hipp has): the
/// names, space-separated, each once for rows that follow each other.
const FUNC_NAMES: &str = "pow median group_concat json_type jsonb_set julianday ntile nullif \
sqlite_compileoption_get json_valid json_quote json_patch -> json_array \
current_timestamp power sqlite_compileoption_used json_remove json_pretty jsonb_patch \
json_object json_insert ->> jsonb_array sin sum quote printf likelihood json_replace \
jsonb_remove jsonb_object jsonb_insert json_extract last_value rank sign sqrt sinh tan \
round rtrim jsonb_replace jsonb_extract nth_value tanh random trim time radians trunc \
total substr replace percentile unhex upper subtype typeof load_extension \
json_group_array avg unistr abs octet_length json_group_object jsonb_group_array \
json_array_length json_array_insert strftime atan asin acos substring randomblob unicode \
jsonb_group_object jsonb_array_insert timediff percent_rank row_number atanh asinh acosh \
cos atan2 string_agg last_insert_rowid sqlite_log unlikely json_error_position cosh ceil \
char unixepoch exp percentile_disc percentile_cont count date concat ceiling \
total_changes changes unistr_quote sqlite_version if coalesce degrees floor glob \
zeroblob hex iif sqlite_source_id concat_ws format datetime cume_dist ln instr json \
dense_rank log ifnull jsonb current_date current_time lag mod log2 like max min lead \
log10 lower ltrim first_value pi length likely json_set geopoly_bbox geopoly_overlap \
geopoly_contains_point geopoly_regular geopoly_json fts5_locale rtreecheck rtreenode \
fts5_source_id geopoly_xform geopoly_within bm25 geopoly_ccw optimize geopoly_debug \
geopoly_blob geopoly_area fts5_insttoken fts5 matchinfo geopoly_svg match \
geopoly_group_bbox highlight fts3_tokenizer snippet rtreedepth fts5_get_locale offsets";

/// Each row's `builtin` (bit 0), `type` (bits 1-2: s, w, a), `narg` plus
/// 4 (bits 3-6) and `flags` (bits 7-9, an index into `FUNC_FLAGS`).
/// Bit 10: the name is the row before's.
const FUNC_CODES: [u16; 196] = [
    49, 171, 299, 1331, 41, 1073, 409, 25, 299, 49, 297, 41, 1073, 425, 49, 49, 409, 289, 49, 297,
    25, 41, 1073, 49, 409, 409, 49, 409, 41, 299, 41, 25, 49, 409, 25, 409, 409, 25, 299, 291, 41,
    41, 41, 41, 41, 1073, 41, 1073, 409, 25, 307, 41, 289, 41, 1073, 25, 41, 41, 299, 49, 1081, 57,
    179, 41, 1073, 41, 425, 41, 553, 1585, 427, 299, 41, 41, 41, 435, 427, 41, 1073, 409, 25, 41,
    41, 41, 49, 1081, 297, 41, 435, 409, 49, 291, 291, 41, 41, 41, 41, 49, 307, 289, 49, 41, 41,
    41, 41, 25, 25, 41, 179, 179, 291, 1323, 25, 9, 41, 289, 289, 41, 289, 1, 1, 41, 41, 49, 41,
    41, 1, 289, 1, 25, 25, 291, 41, 49, 41, 291, 41, 1073, 49, 41, 289, 289, 299, 1339, 1331, 49,
    41, 49, 1081, 9, 1323, 9, 1323, 299, 1339, 1331, 41, 41, 41, 1073, 299, 33, 41, 41, 409, 40,
    48, 56, 64, 40, 688, 152, 176, 32, 88, 48, 152, 40, 168, 552, 40, 40, 296, 168, 176, 1192, 24,
    176, 44, 152, 560, 1576, 152, 168, 152, 168,
];

const FUNC_FLAGS: [i64; 6] = [2099200, 0, 2097152, 3147776, 524288, 3145728];

impl<S: Storage> Connection<S> {
    /// The application-defined functions' rows, after the built-in ones.
    #[cfg(feature = "functions")]
    fn user_functions(&self, rows: &mut Rows) {
        use crate::function::{FunctionFlags as F, Shape};
        self.env.notes.functions.each(&mut |name, nargs, shape, f| {
            let ty: &[u8] = match shape {
                Shape::Scalar => b"s",
                Shape::Aggregate => b"a",
                Shape::Window => b"w",
            };
            // The pin's SQLITE_DETERMINISTIC, _DIRECTONLY, _INNOCUOUS.
            let mut flags = 0;
            for (bit, v) in [
                (F::DETERMINISTIC, 0x800),
                (F::DIRECT_ONLY, 0x8_0000),
                (F::INNOCUOUS, 0x20_0000),
            ] {
                if f.contains(bit) {
                    flags |= v;
                }
            }
            push_row(
                rows,
                &[
                    text(name),
                    int(0),
                    text(ty),
                    text(b"utf8"),
                    int(i64::from(nargs)),
                    int(flags),
                ],
            );
        });
    }

    /// The rows of one of the lists.
    pub(super) fn list_rows(&self, prag: Prag) -> Rows {
        let mut rows: Rows = AVec::new();
        match prag {
            Prag::FunctionList => {
                let mut names = FUNC_NAMES.split(' ');
                let mut name = "";
                for code in &FUNC_CODES {
                    if code >> 10 == 0 {
                        name = names.next().unwrap_or_default();
                    }
                    if !crate::query::builtin_known(name.as_bytes()) {
                        continue;
                    }
                    let c = *code;
                    let ty: &[u8] = match (c >> 1) & 3 {
                        0 => b"s",
                        1 => b"w",
                        _ => b"a",
                    };
                    let flags = FUNC_FLAGS
                        .get(usize::from((c >> 7) & 7))
                        .copied()
                        .unwrap_or(0);
                    push_row(
                        &mut rows,
                        &[
                            text(name.as_bytes()),
                            int(i64::from(c & 1)),
                            text(ty),
                            text(b"utf8"),
                            int(i64::from((c >> 3) & 15) - 4),
                            int(flags),
                        ],
                    );
                }
                #[cfg(feature = "functions")]
                self.user_functions(&mut rows);
            }
            Prag::ModuleList => {
                // The pin's module hash order, of the modules built.
                #[cfg(feature = "rtree")]
                rows.push(row(text(b"rtree_i32")));
                #[cfg(feature = "fts5")]
                {
                    rows.push(row(text(b"fts5vocab")));
                    #[cfg(feature = "fts4")]
                    for n in [&b"fts4aux"[..], b"fts3"] {
                        rows.push(row(text(n)));
                    }
                    rows.push(row(text(b"fts5")));
                    #[cfg(feature = "fts4")]
                    rows.push(row(text(b"fts4")));
                }
                #[cfg(feature = "rtree")]
                rows.push(row(text(b"rtree")));
                #[cfg(feature = "fts4")]
                rows.push(row(text(b"fts3tokenize")));
            }
            Prag::PragmaList => {
                let mut names: AVec<&str> = AVec::new();
                for (n, _) in PRAGMAS.iter() {
                    names.push(n);
                }
                #[cfg(feature = "foreign_keys")]
                for (n, _) in FK_PRAGMAS.iter() {
                    names.push(n);
                }
                crate::arena::sort_by(names.as_mut_slice(), &mut |a, b| a.cmp(b));
                for n in names.iter() {
                    rows.push(row(text(n.as_bytes())));
                }
            }
            // The same list `sqlite_compileoption_get()` walks, as
            // the pin's pragma reads `sqlite3_compileoption_get`.
            Prag::CompileOptions => {
                for o in crate::func::compile_options() {
                    rows.push(row(text(o)));
                }
            }
            _ => {}
        }
        rows
    }
}

fn row(v: OwnedValue) -> AVec<OwnedValue> {
    let mut r = AVec::new();
    r.push(v);
    r
}
