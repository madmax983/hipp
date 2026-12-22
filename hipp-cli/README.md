# hipp-cli

`hipp` is a command-line shell for [hipp](../README.md) that behaves like
SQLite's `sqlite3` shell (pinned to 3.54.1): the same command line, output
modes, dot-commands and error messages. Its output can be diffed byte for
byte against the real shell's, and its main job is the differential test
suite (`hipp-cli/tests/`). It also works for exploring a database.

An SQL error prints the pin's line (`Parse error near line 3: no such
column: bad`, `Error in 2nd command line argument: UNIQUE constraint failed:
t.a`), with the `^--- error here` context where the pin shows it.

It is a separate `std` crate in the workspace, built on the default (`xl`)
profile. It adds 0 bytes to the core library's builds.

## Build and run

```bash
cargo run -p hipp-cli -- [OPTIONS] [FILENAME [SQL...]]
```

```bash
cargo build -p hipp-cli --release
```

The release binary is `target/release/hipp`. With no FILENAME the database
is `:memory:`. A named file is created when something is first written to
it.

## Modes of use

**One-shot.** Each SQL argument is run in order:

```text
$ hipp demo.db "CREATE TABLE t(a, b)" "INSERT INTO t VALUES (1, 'x'), (2, NULL)"
$ hipp -box demo.db "SELECT * FROM t"
╭───┬───╮
│ a │ b │
╞═══╪═══╡
│ 1 │ x │
│ 2 │   │
╰───┴───╯
```

**Batch.** Statements and dot-commands on stdin:

```text
$ printf '.mode json\nSELECT * FROM t;\n' | hipp demo.db
[{"a":1,"b":"x"},
{"a":2,"b":null}]
```

**Interactive.** Run `hipp demo.db` in a terminal. The prompts are the
pin's (`.prompt` changes them). There is no line editing.

## Options

The command line is the `sqlite3` shell's (each option also spelled `--x`).
`-help` prints the whole list.

| option | |
|---|---|
| `-help`, `-version` | usage, and `3.54.1 ... hipp-0.16.0` |
| `-list`, `-csv`, `-column`, `-line`, `-box`, `-markdown`, `-table`, `-quote`, `-json`, `-tabs`, `-ascii`, `-html`, `-psql` | the output mode |
| `-header`, `-noheader`, `-separator SEP`, `-newline SEP`, `-nullvalue TEXT`, `-escape MODE`, `-screenwidth N` | output formatting |
| `-readonly`, `-ifexists`, `-nofollow`, `-deserialize`, `-maxsize N` | how the database is opened |
| `-cmd COMMAND`, `-init FILE`, `-noinit` | what runs first. A start-up file is read as the pin reads it |
| `-bail`, `-echo`, `-eqp`, `-batch`, `-interactive` | how input runs |
| `--`, `-` | end of options |

A database may be named by a URI: `file:demo.db?mode=ro`.

The options that set SQLite's own memory use (`-heap`, `-mmap`, `-pagecache`,
`-lookaside`, `-threadsafe`) are read and change nothing. These are refused
by name: `-append`, `-eqpfull`, `-memtrace`, `-pcachetrace`, `-safe`,
`-stats`, `-vfs`, `-vfstrace`.

```text
$ hipp -safe demo.db "SELECT 1"
hipp: Error: option not supported by hipp: -safe
```

## Dot-commands

A command may be shortened wherever the pin's shell takes the short form
(`.ta`, `.sc`, `.h`).

| command | |
|---|---|
| `.tables`, `.indexes`, `.schema`, `.fullschema`, `.databases` | the schema |
| `.dump`, `.sha3sum`, `.dbtotxt`, `.selftest` | the content, as SQL, a hash, a hex dump, or checked |
| `.import FILE TABLE` | load CSV or other separated text, from a file, a command (`"\|cmd"`) or the script itself (`<<END`) |
| `.open`, `.connection`, `.backup`, `.save`, `.restore`, `.clone` | databases and copies of them |
| `.mode`, `.headers`, `.separator`, `.nullvalue`, `.width`, `.crlf` | formatting: every output mode of the pin, and every `.mode` option |
| `.output`, `.once`, `.excel`, `.www` | where output goes: a file, a command, a spreadsheet, a browser |
| `.testcase`, `.check` | test scripts |
| `.parameter` | bound parameters, bound by name |
| `.read`, `.shell`, `.system`, `.cd`, `.print` | scripts and the system |
| `.echo`, `.bail`, `.changes`, `.timer`, `.eqp on\|off`, `.explain`, `.trace`, `.show`, `.limit`, `.timeout`, `.prompt`, `.version`, `.help` | settings and helpers |
| `.exit [N]`, `.quit` | leave |

### What is refused

These need something hipp does not have. Each is refused by name (`Error:
.expert is not supported by hipp`), and `.help` lists them because the pin's
does:

- `.auth`, `.dbconfig`, `.diskused`, `.expert`, `.filectrl`, `.imposter`,
  `.intck`, `.lint`, `.load`, `.progress`, `.testctrl`, `.vfsinfo`,
  `.vfslist`, `.vfsname`;
- `.log` to a file, `.stats on`, `.eqp trigger` and `.eqp full` (hipp has no
  bytecode to list), and `--append` on `.open` and `.backup`;
- `.limit` changes `expr_depth`, `parser_depth`, `trigger_depth` and
  `worker_threads` only.

`.recover`, `.dbinfo`, `.archive`, `.session`, `.iotrace` and `.unmodule` are
unknown commands, as they are in the pinned build.

### Known differences

- `.databases` does not show `read-txn`.
- `EXPLAIN QUERY PLAN` rows shown raw (`.explain off`) have hipp's own ids.
- `.trace` does not show the statements of triggers, or those the shell runs
  for its own commands.
- `.dbtotxt` works. The pinned build lacks the table it reads and prints
  an error.
- An input line that is not UTF-8 is kept byte for byte in a string literal.
  Elsewhere in SQL it is refused.

## Parameters and query plans

```text
$ printf "EXPLAIN QUERY PLAN SELECT * FROM t WHERE rowid=1;\n.parameter set :x 2\nSELECT * FROM t WHERE a = :x;\n" | hipp demo.db
QUERY PLAN
`--SEARCH t USING INTEGER PRIMARY KEY (rowid=?)
2|
```

## Differential tests

`hipp-cli/tests/cli_*.rs` run the same input through `hipp` and the pinned
`sqlite3` and compare stdout, stderr and exit codes. They need the oracle:
build it with `cargo xtask oracle`, or set `HIPP_ORACLE` to a 3.54.1
`sqlite3` binary. See [`CONTRIBUTING.md`](../CONTRIBUTING.md).

```bash
cargo test -p hipp-cli
```
