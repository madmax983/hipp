//! SQLite-compatible result codes and message text for [`Error`]
//! (v0.17).
//!
//! hipp's errors stay string-free values (SPEC §5.8): nothing here is
//! stored in an error. These are lookups from a variant to what the pin
//! (SQLite 3.54.1) reports for the same failure: its extended result
//! code ([`ResultCode`]) and its `sqlite3_errmsg()` text. Code that does
//! not call them does not link them, so a profile only pays for the
//! table when it prints errors.
//!
//! Where the pin's message names an object (`no such table: t`,
//! `UNIQUE constraint failed: t.a`), hipp's error does not carry the
//! name, so [`Error::message`] gives the text before the name
//! (`no such table`). A parse error carries its byte offset, so
//! [`Error::message_in`] renders the pin's whole message from the SQL
//! text (`near "FROM": syntax error`, `incomplete input`,
//! `unrecognized token: "'abc"`).

use core::fmt;

use super::{Error, ParseKind, SchemaKind, Size};

/// A SQLite result code: a primary code (`SQLITE_CONSTRAINT`, 19) in the
/// low byte, and for an extended code (`SQLITE_CONSTRAINT_UNIQUE`,
/// 2067) the sub-kind above it. The values are SQLite's, so a caller
/// can compare them with any SQLite binding's codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResultCode(CodeBits);
/// (Two bytes on a microcontroller, high one first so that they order like
/// the number: with them an [`Error`] is four. See `Size`.)
#[cfg(target_os = "none")]
type CodeBits = [u8; 2];
#[cfg(not(target_os = "none"))]
type CodeBits = i32;

impl ResultCode {
    /// `SQLITE_ERROR`: generic error (SQL logic error, missing object).
    pub const ERROR: Self = Self::from_raw(1);
    /// `SQLITE_BUSY`: another connection holds the database.
    pub const BUSY: Self = Self::from_raw(5);
    /// `SQLITE_BUSY_SNAPSHOT`: a write from an outdated WAL snapshot.
    pub const BUSY_SNAPSHOT: Self = Self::from_raw(5 | (2 << 8));
    /// `SQLITE_LOCKED`: a conflict within the same connection.
    pub const LOCKED: Self = Self::from_raw(6);
    /// `SQLITE_NOMEM`: an allocation (here: an arena or the cache) failed.
    pub const NOMEM: Self = Self::from_raw(7);
    /// `SQLITE_READONLY`: a write the connection may not make
    /// (`PRAGMA query_only`).
    pub const READONLY: Self = Self::from_raw(8);
    /// `SQLITE_IOERR`: the storage device reported an error.
    pub const IOERR: Self = Self::from_raw(10);
    /// `SQLITE_CORRUPT`: the file's bytes violate the format.
    pub const CORRUPT: Self = Self::from_raw(11);
    /// `SQLITE_FULL`: no room for the row (or the rowid space is spent).
    pub const FULL: Self = Self::from_raw(13);
    /// `SQLITE_CANTOPEN`: a database file could not be opened.
    pub const CANTOPEN: Self = Self::from_raw(14);
    /// `SQLITE_SCHEMA`: another connection changed the schema.
    #[cfg(feature = "locking")]
    pub const SCHEMA: Self = Self::from_raw(17);
    /// `SQLITE_TOOBIG`: a string or blob past the length limit.
    pub const TOOBIG: Self = Self::from_raw(18);
    /// `SQLITE_CONSTRAINT`: a constraint was violated.
    pub const CONSTRAINT: Self = Self::from_raw(19);
    /// `SQLITE_MISMATCH`: a value of the wrong type for a rowid.
    pub const MISMATCH: Self = Self::from_raw(20);
    /// `SQLITE_MISUSE`: the API was called out of order.
    pub const MISUSE: Self = Self::from_raw(21);
    /// `SQLITE_RANGE`: a bind index out of range.
    pub const RANGE: Self = Self::from_raw(25);
    /// `SQLITE_NOTADB`: the file is not a database.
    pub const NOTADB: Self = Self::from_raw(26);
    /// `SQLITE_ERROR_MISSING_COLLSEQ`: no such collation sequence.
    pub const ERROR_MISSING_COLLSEQ: Self = Self::from_raw(1 | (1 << 8));
    /// `SQLITE_CORRUPT_VTAB`: a virtual table's own storage is corrupt.
    pub const CORRUPT_VTAB: Self = Self::from_raw(11 | (1 << 8));
    /// `SQLITE_CONSTRAINT_CHECK`.
    pub const CONSTRAINT_CHECK: Self = Self::from_raw(19 | (1 << 8));
    /// `SQLITE_CONSTRAINT_FOREIGNKEY`.
    pub const CONSTRAINT_FOREIGNKEY: Self = Self::from_raw(19 | (3 << 8));
    /// `SQLITE_CONSTRAINT_NOTNULL`.
    pub const CONSTRAINT_NOTNULL: Self = Self::from_raw(19 | (5 << 8));
    /// `SQLITE_CONSTRAINT_PRIMARYKEY`.
    pub const CONSTRAINT_PRIMARYKEY: Self = Self::from_raw(19 | (6 << 8));
    /// `SQLITE_CONSTRAINT_TRIGGER`: a trigger program's `RAISE()`.
    pub const CONSTRAINT_TRIGGER: Self = Self::from_raw(19 | (7 << 8));
    /// `SQLITE_CONSTRAINT_UNIQUE`.
    pub const CONSTRAINT_UNIQUE: Self = Self::from_raw(19 | (8 << 8));
    /// `SQLITE_CONSTRAINT_DATATYPE`: a STRICT column's type.
    pub const CONSTRAINT_DATATYPE: Self = Self::from_raw(19 | (12 << 8));

    /// The result code with SQLite's integer value `code`.
    #[must_use]
    #[cfg(not(target_os = "none"))]
    pub const fn from_raw(code: i32) -> Self {
        Self(code)
    }
    /// The code with this value: SQLite's integer, or one of the
    /// application's own. One over 65,535 does not fit an [`Error`] on a
    /// microcontroller, and keeps only its primary code.
    #[must_use]
    #[cfg(target_os = "none")]
    pub const fn from_raw(code: i32) -> Self {
        let [a, b, c, d] = code.to_be_bytes();
        Self(if a == 0 && b == 0 { [c, d] } else { [0, d] })
    }

    /// The code as SQLite's integer (`sqlite3_extended_errcode()`).
    #[must_use]
    #[cfg(not(target_os = "none"))]
    pub const fn get(self) -> i32 {
        self.0
    }
    /// The code as SQLite's integer (`sqlite3_extended_errcode()`).
    #[must_use]
    #[cfg(target_os = "none")]
    pub const fn get(self) -> i32 {
        let [a, b] = self.0;
        i32::from_be_bytes([0, 0, a, b])
    }

    /// The primary code (`sqlite3_errcode()` without extended result
    /// codes): the low byte.
    #[must_use]
    pub const fn primary(self) -> Self {
        Self::from_raw(self.get() & 0xff)
    }

    /// SQLite's symbolic name, such as `SQLITE_CONSTRAINT_UNIQUE`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self.get() {
            1 => "SQLITE_ERROR",
            5 => "SQLITE_BUSY",
            6 => "SQLITE_LOCKED",
            7 => "SQLITE_NOMEM",
            8 => "SQLITE_READONLY",
            10 => "SQLITE_IOERR",
            11 => "SQLITE_CORRUPT",
            13 => "SQLITE_FULL",
            14 => "SQLITE_CANTOPEN",
            #[cfg(feature = "locking")]
            17 => "SQLITE_SCHEMA",
            18 => "SQLITE_TOOBIG",
            19 => "SQLITE_CONSTRAINT",
            20 => "SQLITE_MISMATCH",
            21 => "SQLITE_MISUSE",
            25 => "SQLITE_RANGE",
            26 => "SQLITE_NOTADB",
            257 => "SQLITE_ERROR_MISSING_COLLSEQ",
            #[cfg(feature = "locking")]
            517 => "SQLITE_BUSY_SNAPSHOT",
            267 => "SQLITE_CORRUPT_VTAB",
            275 => "SQLITE_CONSTRAINT_CHECK",
            787 => "SQLITE_CONSTRAINT_FOREIGNKEY",
            1299 => "SQLITE_CONSTRAINT_NOTNULL",
            1555 => "SQLITE_CONSTRAINT_PRIMARYKEY",
            1811 => "SQLITE_CONSTRAINT_TRIGGER",
            2067 => "SQLITE_CONSTRAINT_UNIQUE",
            3091 => "SQLITE_CONSTRAINT_DATATYPE",
            _ => "SQLITE_UNKNOWN",
        }
    }

    /// SQLite's `sqlite3_errstr()` text for the primary code, such as
    /// `constraint failed`.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self.get() & 0xff {
            1 => "SQL logic error",
            5 => "database is locked",
            6 => "database table is locked",
            7 => "out of memory",
            10 => "disk I/O error",
            11 => "database disk image is malformed",
            13 => "database or disk is full",
            14 => "unable to open database file",
            18 => "string or blob too big",
            19 => "constraint failed",
            20 => "datatype mismatch",
            21 => "bad parameter or other API misuse",
            25 => "column index out of range",
            26 => "file is not a database",
            _ => "unknown error",
        }
    }
}

impl fmt::Display for ResultCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl SchemaKind {
    /// The pin's extended result code for this failure.
    #[must_use]
    pub const fn result_code(self) -> ResultCode {
        self.info().0
    }

    /// The pin's message for this failure, up to the object name it
    /// would add (`no such table` for `no such table: t`).
    #[must_use]
    pub const fn message(self) -> &'static str {
        self.info().1
    }

    #[allow(clippy::too_many_lines)]
    const fn info(self) -> (ResultCode, &'static str) {
        use ResultCode as C;
        match self {
            Self::UnknownTable => (C::ERROR, "no such table"),
            Self::UnknownColumn => (C::ERROR, "no such column"),
            Self::DuplicateTable => (C::ERROR, "table already exists"),
            Self::DuplicateRowid => (C::CONSTRAINT_PRIMARYKEY, "UNIQUE constraint failed"),
            Self::ColumnCountMismatch => (
                C::ERROR,
                "number of values does not match number of columns",
            ),
            Self::DatatypeMismatch | Self::MissingRowidValue => (C::MISMATCH, "datatype mismatch"),
            Self::UniqueViolation => (C::CONSTRAINT_UNIQUE, "UNIQUE constraint failed"),
            Self::NotNullViolation => (C::CONSTRAINT_NOTNULL, "NOT NULL constraint failed"),
            Self::UnknownIndex => (C::ERROR, "no such index"),
            #[cfg(feature = "expr_index")]
            Self::NoQuerySolution => (C::ERROR, "no query solution"),
            Self::DropAutoIndex => (
                C::ERROR,
                "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
            ),
            Self::DuplicateIndex => (C::ERROR, "index already exists"),
            Self::AmbiguousColumn => (C::ERROR, "ambiguous column name"),
            Self::NoTablesSpecified => (C::ERROR, "no tables specified"),
            Self::TooManyColumns => (C::ERROR, "too many columns in result set"),
            Self::TooManyTables => (C::ERROR, "at most 64 tables in a join"),
            Self::DuplicateColumn => (C::ERROR, "duplicate column name"),
            Self::CannotAddColumn => (C::ERROR, "Cannot add a column with this definition"),
            Self::UnknownView => (C::ERROR, "no such view"),
            Self::DuplicateView => (C::ERROR, "view already exists"),
            Self::IsView => (C::ERROR, "cannot modify a view"),
            Self::IsTable => (C::ERROR, "use DROP TABLE to delete a table"),
            Self::UsingColumnMissing => (
                C::ERROR,
                "cannot join using column - column not present in both tables",
            ),
            Self::OnReferencesLaterSource => (C::ERROR, "ON clause references tables to its right"),
            Self::TermOutOfRange => (C::ERROR, "term out of range"),
            Self::MisusedAggregate => (C::ERROR, "misuse of aggregate function"),
            Self::HavingWithoutAggregate => (C::ERROR, "HAVING clause on a non-aggregate query"),
            Self::IntegerOverflow => (C::ERROR, "integer overflow"),
            Self::CheckViolation => (C::CONSTRAINT_CHECK, "CHECK constraint failed"),
            Self::NotConstantDefault => (C::ERROR, "default value of column is not constant"),
            Self::GeneratedColumnLoop => (C::ERROR, "generated column loop"),
            Self::InvalidGeneratedColumn => (C::ERROR, "invalid generated column"),
            Self::SubqueryInConstraint => (C::ERROR, "subqueries prohibited in CHECK constraints"),
            Self::GeneratedColumnWrite => (C::ERROR, "cannot INSERT into generated column"),
            Self::StrictTypeViolation => (C::CONSTRAINT_DATATYPE, "cannot store value in column"),
            Self::StrictColumnType => (C::ERROR, "unknown datatype"),
            Self::UpdateTargetInFrom => (
                C::ERROR,
                "target object/alias may not appear in FROM clause",
            ),
            Self::UnknownCollation => (C::ERROR_MISSING_COLLSEQ, "no such collation sequence"),
            Self::EscapeNotSingleChar => (C::ERROR, "ESCAPE expression must be a single character"),
            Self::PatternTooComplex => (C::ERROR, "LIKE or GLOB pattern too complex"),
            #[cfg(feature = "params")]
            Self::ParameterNotAllowed => (C::ERROR, "parameters are not allowed in views"),
            #[cfg(feature = "sql")]
            Self::RowValueMisused => (C::ERROR, "row value misused"),
            Self::UnknownFunction => (C::ERROR, "no such function"),
            Self::WrongArgumentCount => (C::ERROR, "wrong number of arguments to function"),
            #[cfg(feature = "sql")]
            Self::LikelihoodNotConstant => (
                C::ERROR,
                "second argument to likelihood() must be a constant between 0.0 and 1.0",
            ),
            #[cfg(feature = "functions")]
            Self::Function { code } => (code, code.description()),
            #[cfg(any(feature = "functions", feature = "pragma_settings"))]
            Self::UnsafeFunction => (C::ERROR, "unsafe use of"),
            #[cfg(feature = "functions")]
            Self::FunctionDefinition => (C::MISUSE, "bad parameter or other API misuse"),
            #[cfg(feature = "sql")]
            Self::NonDeterministic => (
                C::ERROR,
                "non-deterministic functions prohibited in generated columns",
            ),
            #[cfg(feature = "datetime")]
            Self::LocalTimeUnavailable => (C::ERROR, "local time unavailable"),
            #[cfg(feature = "expr_index")]
            Self::SubqueryInIndex => (C::ERROR, "subqueries prohibited in index expressions"),
            #[cfg(feature = "expr_index")]
            Self::QualifiedIndexColumn => (
                C::ERROR,
                "the \".\" operator prohibited in index expressions",
            ),
            #[cfg(feature = "sql")]
            Self::TooBig => (C::TOOBIG, "string or blob too big"),
            Self::DistinctAggregateArgs => (
                C::ERROR,
                "DISTINCT aggregates must have exactly one argument",
            ),
            #[cfg(feature = "sql")]
            Self::OrderByNonAggregate => (C::ERROR, "ORDER BY may not be used with non-aggregate"),
            #[cfg(feature = "sql")]
            Self::FilterNonAggregate => (C::ERROR, "FILTER may not be used with non-aggregate"),
            #[cfg(feature = "sql")]
            Self::PercentileFraction => (C::ERROR, "the fraction argument is not in range"),
            #[cfg(feature = "sql")]
            Self::PercentileFractionVaries => (
                C::ERROR,
                "the fraction argument is not the same for all input rows",
            ),
            #[cfg(feature = "sql")]
            Self::PercentileNotNumeric => (C::ERROR, "input is not numeric"),
            #[cfg(feature = "sql")]
            Self::PercentileInfinite => (C::ERROR, "Inf input"),
            #[cfg(feature = "window")]
            Self::MisusedWindow => (C::ERROR, "misuse of window function"),
            #[cfg(feature = "window")]
            Self::NotWindowFunction => (C::ERROR, "may not be used as a window function"),
            #[cfg(feature = "window")]
            Self::WindowDistinct => (C::ERROR, "DISTINCT is not supported for window functions"),
            #[cfg(feature = "window")]
            Self::WindowClauseMisused => (
                C::ERROR,
                "FILTER clause may only be used with aggregate window functions",
            ),
            #[cfg(feature = "window")]
            Self::NoSuchWindow => (C::ERROR, "no such window"),
            #[cfg(feature = "window")]
            Self::WindowOverride => (C::ERROR, "cannot override clause of window"),
            #[cfg(feature = "window")]
            Self::RangeOffsetOrder => (
                C::ERROR,
                "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression",
            ),
            #[cfg(feature = "window")]
            Self::FrameStartOffset => (
                C::ERROR,
                "frame starting offset must be a non-negative integer",
            ),
            #[cfg(feature = "window")]
            Self::FrameEndOffset => (
                C::ERROR,
                "frame ending offset must be a non-negative integer",
            ),
            #[cfg(feature = "window")]
            Self::NthValueArgument => (
                C::ERROR,
                "second argument to nth_value must be a positive integer",
            ),
            #[cfg(feature = "window")]
            Self::NtileArgument => (C::ERROR, "argument of ntile must be a positive integer"),
            #[cfg(feature = "window")]
            Self::RecursiveWindow => (C::ERROR, "cannot use window functions in recursive queries"),
            Self::ForeignKeyColumns => (
                C::ERROR,
                "number of columns in foreign key does not match the number of columns in the referenced table",
            ),
            #[cfg(feature = "foreign_keys")]
            Self::ForeignKeyViolation => {
                (C::CONSTRAINT_FOREIGNKEY, "FOREIGN KEY constraint failed")
            }
            #[cfg(feature = "foreign_keys")]
            Self::ForeignKeyMismatch => (C::ERROR, "foreign key mismatch"),
            #[cfg(feature = "sql")]
            Self::ReferencesDefault => (
                C::ERROR,
                "Cannot add a REFERENCES column with non-NULL default value",
            ),
            Self::ReservedName => (C::ERROR, "object name reserved for internal use"),
            #[cfg(feature = "sql")]
            Self::UnknownDatabase => (C::ERROR, "unknown database"),
            #[cfg(feature = "sql")]
            Self::UnknownEncoding => (C::ERROR, "unsupported encoding"),
            #[cfg(feature = "sql")]
            Self::SchemaTableReadOnly => (C::ERROR, "table sqlite_master may not be modified"),
            #[cfg(feature = "sql")]
            Self::CircularView => (C::ERROR, "view is circularly defined"),
            #[cfg(feature = "sql")]
            Self::CircularReference => (C::ERROR, "circular reference"),
            #[cfg(feature = "sql")]
            Self::RecursiveReferences => (C::ERROR, "multiple references to recursive table"),
            #[cfg(feature = "sql")]
            Self::RecursiveAggregate => (C::ERROR, "recursive aggregate queries not supported"),
            #[cfg(feature = "sql")]
            Self::DuplicateCteName => (C::ERROR, "duplicate WITH table name"),
            #[cfg(feature = "sql")]
            Self::NestedTooDeep => (C::ERROR, "VIEWs and/or subqueries nested too deep"),
            #[cfg(feature = "sql")]
            Self::NoSuchSavepoint => (C::ERROR, "no such savepoint"),
            #[cfg(feature = "sql")]
            Self::VacuumInTransaction => (C::ERROR, "cannot VACUUM from within a transaction"),
            #[cfg(feature = "sql")]
            Self::VacuumTarget => (C::ERROR, "output file already exists"),
            #[cfg(feature = "sql")]
            Self::SafetyLevelInTransaction => (
                C::ERROR,
                "Safety level may not be changed inside a transaction",
            ),
            #[cfg(feature = "wal")]
            Self::WalModeInTransaction => (
                C::ERROR,
                "cannot change into wal mode from within a transaction",
            ),
            #[cfg(feature = "wal")]
            Self::CheckpointLocked => (C::LOCKED, "database table is locked"),
            #[cfg(feature = "sql")]
            Self::ReindexTarget => (C::ERROR, "unable to identify the object to be reindexed"),
            #[cfg(any(feature = "indexes", feature = "query"))]
            Self::SystemTable => (C::ERROR, "system table may not be modified"),
            #[cfg(feature = "sql")]
            Self::AutoincrementNotIntegerPk => (
                C::ERROR,
                "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
            ),
            #[cfg(feature = "without_rowid")]
            Self::AutoincrementWithoutRowid => (
                C::ERROR,
                "AUTOINCREMENT not allowed on WITHOUT ROWID tables",
            ),
            #[cfg(feature = "sql")]
            Self::RowidAliasName => (C::ERROR, "cannot rename to rowid alias"),
            #[cfg(feature = "sql")]
            Self::CannotDropColumn => (C::ERROR, "cannot drop column"),
            #[cfg(feature = "alter_constraints")]
            Self::ConstraintFailed => (C::CONSTRAINT, "constraint failed"),
            #[cfg(feature = "alter_constraints")]
            Self::UnknownConstraint => (C::ERROR, "no such constraint"),
            #[cfg(feature = "alter_constraints")]
            Self::DuplicateConstraint => (C::ERROR, "constraint already exists"),
            #[cfg(feature = "alter_constraints")]
            Self::CannotDropConstraint => (C::ERROR, "constraint may not be dropped"),
            #[cfg(feature = "sql")]
            Self::DatabaseFull => (C::FULL, "database or disk is full"),
            #[cfg(feature = "sql")]
            Self::ReadOnlyDatabase => (C::READONLY, "attempt to write a readonly database"),
            #[cfg(feature = "sql")]
            Self::TempStoreInTransaction => (
                C::ERROR,
                "temporary storage cannot be changed from within a transaction",
            ),
            #[cfg(feature = "pragma_settings")]
            Self::NotWritableDirectory => (C::ERROR, "not a writable directory"),
            #[cfg(feature = "pragma_settings")]
            Self::UnsafeVirtualTable => (C::ERROR, "unsafe use of virtual table"),
            Self::TableHasTriggers => (C::ERROR, "table has triggers this build cannot run"),
            #[cfg(feature = "triggers")]
            Self::DuplicateTrigger => (C::ERROR, "trigger already exists"),
            #[cfg(feature = "triggers")]
            Self::UnknownTrigger => (C::ERROR, "no such trigger"),
            #[cfg(feature = "triggers")]
            Self::TriggerOnView => (C::ERROR, "cannot create BEFORE trigger on view"),
            #[cfg(feature = "triggers")]
            Self::InsteadOfTable => (C::ERROR, "cannot create INSTEAD OF trigger on table"),
            #[cfg(feature = "triggers")]
            Self::TriggerQualifiedTarget => (
                C::ERROR,
                "qualified table names are not allowed on INSERT, UPDATE, and DELETE statements within triggers",
            ),
            #[cfg(feature = "triggers")]
            Self::TriggerIndexedTarget => (
                C::ERROR,
                "the INDEXED BY clause is not allowed on UPDATE or DELETE statements within triggers",
            ),
            #[cfg(feature = "sql")]
            Self::ReturningTableStar => (C::ERROR, "RETURNING may not use \"TABLE.*\" wildcards"),
            #[cfg(feature = "triggers")]
            Self::TriggerReturning => (C::ERROR, "cannot use RETURNING in a trigger"),
            #[cfg(feature = "triggers")]
            Self::TriggerTempReference => (
                C::ERROR,
                "trigger cannot reference objects in database temp",
            ),
            #[cfg(feature = "triggers")]
            Self::RaiseOutsideTrigger => (
                C::ERROR,
                "RAISE() may only be used within a trigger-program",
            ),
            #[cfg(feature = "triggers")]
            Self::RaiseRollback | Self::RaiseAbort | Self::RaiseFail | Self::RaiseIgnore => {
                (C::CONSTRAINT_TRIGGER, "constraint failed")
            }
            #[cfg(any(feature = "triggers", feature = "foreign_keys"))]
            Self::TriggerDepth => (C::ERROR, "too many levels of trigger recursion"),
            #[cfg(feature = "triggers")]
            Self::UpsertView => (C::ERROR, "cannot UPSERT a view"),
            #[cfg(feature = "sql")]
            Self::UnicodeEscape => (C::ERROR, "invalid Unicode escape"),
            #[cfg(feature = "json")]
            Self::JsonMalformed => (C::ERROR, "malformed JSON"),
            #[cfg(feature = "json")]
            Self::JsonBadPath => (C::ERROR, "bad JSON path"),
            #[cfg(feature = "json")]
            Self::JsonPathTooDeep => (C::ERROR, "JSON path too deep"),
            #[cfg(feature = "json")]
            Self::JsonNestedTooDeep => (C::ERROR, "JSON nested too deep"),
            #[cfg(feature = "json")]
            Self::JsonBlobValue => (C::ERROR, "JSON cannot hold BLOB values"),
            #[cfg(feature = "json")]
            Self::JsonObjectOddArgs => (
                C::ERROR,
                "json_object() requires an even number of arguments",
            ),
            #[cfg(feature = "json")]
            Self::JsonObjectLabel => (C::ERROR, "json_object() labels must be TEXT"),
            #[cfg(feature = "json")]
            Self::JsonOddArgs => (C::ERROR, "json_set() needs an odd number of arguments"),
            #[cfg(feature = "json")]
            Self::JsonValidFlags => (
                C::ERROR,
                "FLAGS parameter to json_valid() must be between 1 and 15",
            ),
            #[cfg(feature = "json")]
            Self::JsonNotArrayElement => (C::ERROR, "not an array element"),
            #[cfg(feature = "attach")]
            Self::DatabaseInUse => (C::ERROR, "database is already in use"),
            #[cfg(feature = "attach")]
            Self::TooManyAttached => (C::ERROR, "too many attached databases - max 10"),
            #[cfg(feature = "attach")]
            Self::CannotOpenDatabase => (C::ERROR, "unable to open database"),
            #[cfg(feature = "attach")]
            Self::CannotDetach => (C::ERROR, "cannot detach database"),
            #[cfg(feature = "attach")]
            Self::NoSuchDatabase => (C::ERROR, "no such database"),
            #[cfg(feature = "attach")]
            Self::DatabaseLocked => (C::ERROR, "database is locked"),
            #[cfg(feature = "locking")]
            Self::SchemaChanged => (C::SCHEMA, "database schema has changed"),
            #[cfg(feature = "attach")]
            Self::AttachEncoding => (
                C::ERROR,
                "attached databases must use the same text encoding as main database",
            ),
            #[cfg(feature = "attach")]
            Self::CrossDatabaseReference => {
                (C::ERROR, "cannot reference objects in another database")
            }
            #[cfg(feature = "vtab")]
            Self::NoSuchModule => (C::ERROR, "no such module"),
            #[cfg(feature = "vtab")]
            Self::ShadowReadOnly | Self::VtabReadOnly => (C::ERROR, "table may not be modified"),
            #[cfg(feature = "vtab")]
            Self::ShadowNoDrop => (C::ERROR, "table may not be dropped"),
            #[cfg(feature = "vtab")]
            Self::VtabNotIndexable => (C::ERROR, "virtual tables may not be indexed"),
            #[cfg(feature = "vtab")]
            Self::VtabNotAlterable => (C::ERROR, "virtual tables may not be altered"),
            #[cfg(feature = "vtab")]
            Self::VtabCorrupt => (C::CORRUPT_VTAB, "database disk image is malformed"),
            #[cfg(feature = "vtab")]
            Self::SeriesFirstArgument => (
                C::ERROR,
                "first argument to \"generate_series()\" missing or unusable",
            ),
            #[cfg(feature = "vtab")]
            Self::VtabTooManyRows => (
                C::ERROR,
                "virtual table gave more rows than the configured bound",
            ),
            #[cfg(feature = "rtree")]
            Self::RtreeTooFewColumns => (C::ERROR, "Too few columns for an rtree table"),
            #[cfg(feature = "rtree")]
            Self::RtreeTooManyColumns => (C::ERROR, "Too many columns for an rtree table"),
            #[cfg(feature = "rtree")]
            Self::RtreeWrongColumns => (C::ERROR, "Wrong number of columns for an rtree table"),
            #[cfg(feature = "rtree")]
            Self::RtreeAuxNotLast => (C::ERROR, "Auxiliary rtree columns must be last"),
            #[cfg(feature = "rtree")]
            Self::RtreeConstraint => (C::CONSTRAINT, "rtree constraint failed"),
            #[cfg(feature = "rtree")]
            Self::RtreeDepthArgument => (C::ERROR, "Invalid argument to rtreedepth()"),
            #[cfg(feature = "fts5")]
            Self::Fts5Definition => (C::ERROR, "malformed fts5 table definition"),
            #[cfg(feature = "fts5")]
            Self::Fts5Tokenizer => (C::ERROR, "no such tokenizer"),
            #[cfg(feature = "fts5")]
            Self::Fts5Syntax => (C::ERROR, "fts5: syntax error"),
            #[cfg(feature = "fts5")]
            Self::Fts5NoColumn => (C::ERROR, "no such column"),
            #[cfg(feature = "fts5")]
            Self::Fts5Unsupported => (C::ERROR, "fts5: query not supported by this table"),
            #[cfg(feature = "fts5")]
            Self::Fts5Context => (C::ERROR, "unable to use function in the requested context"),
            #[cfg(feature = "fts5")]
            Self::Fts5Arguments => (C::ERROR, "wrong number of arguments to function"),
            #[cfg(feature = "fts5")]
            Self::Fts5Command => (C::ERROR, "SQL logic error"),
            #[cfg(feature = "fts5")]
            Self::Fts5Contentless => (C::ERROR, "cannot DELETE from contentless fts5 table"),
            #[cfg(feature = "fts5")]
            Self::Fts5SecureDelete => (
                C::ERROR,
                "secure-delete on an fts5 table needs the fts5_delete feature",
            ),
            #[cfg(feature = "fts5_delete")]
            Self::Fts5ContentlessSubset => (
                C::ERROR,
                "cannot UPDATE a subset of columns on fts5 contentless-delete table",
            ),
            #[cfg(feature = "fts4")]
            Self::Fts4Definition => (C::ERROR, "malformed fts4 table definition"),
            #[cfg(feature = "fts4")]
            Self::Fts4Query => (C::ERROR, "malformed MATCH expression"),
            #[cfg(feature = "fts4")]
            Self::Fts4Function => (C::ERROR, "illegal argument to an fts4 function"),
            #[cfg(feature = "fts4")]
            Self::Fts4Constraint => (C::CONSTRAINT, "constraint failed"),
        }
    }
}

impl ParseKind {
    /// The pin's message for this failure when the SQL text is not at
    /// hand (`syntax error` for `near "X": syntax error`); see
    /// [`Error::message_in`] for the whole message.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::UnexpectedToken
            | Self::UnsupportedStatement
            | Self::UnsupportedClause
            | Self::TrailingInput => "syntax error",
            Self::UnexpectedEof => "incomplete input",
            Self::InvalidLiteral => "unrecognized token",
            #[cfg(feature = "explain")]
            Self::ExplainBytecode => "EXPLAIN bytecode listing is not supported by hipp",
            Self::RecursionLimit => "parser stack overflow",
            Self::ExprTooDeep => "Expression tree is too large (maximum depth 1000)",
            Self::StatementTooLong => "statement too long",
            Self::TooManyColumns => "too many columns",
            Self::TooManyTerms => "too many terms in ORDER BY clause",
            Self::TooManyArguments => "too many arguments on function",
            Self::TooManyCompoundTerms => "too many terms in compound SELECT",
            Self::UnknownJoinType => "unknown join type",
            Self::NaturalJoinConstraint => "a NATURAL join may not have an ON or USING clause",
            Self::RequiresEvaluator => {
                "CHECK, generated column or expression DEFAULT needs the query feature"
            }
            #[cfg(not(feature = "sql"))]
            Self::RequiresConflictResolution => "ON CONFLICT clause needs the sql feature",
            #[cfg(feature = "sql")]
            Self::ConflictingOnConflict => "conflicting ON CONFLICT clauses specified",
            #[cfg(feature = "params")]
            Self::VariableNumber => "variable number must be between ?1 and ?32766",
            #[cfg(feature = "params")]
            Self::TooManyVariables => "too many SQL variables",
            Self::HexLiteralTooBig => "hex literal too big",
            #[cfg(feature = "window")]
            Self::UnsupportedFrame => "unsupported frame specification",
            #[cfg(feature = "without_rowid")]
            Self::UnknownTableOption => "unknown table option",
            #[cfg(feature = "without_rowid")]
            Self::PrimaryKeyMissing => "PRIMARY KEY missing on table",
        }
    }
}

impl<E> Error<E> {
    /// The pin's extended result code for this error
    /// (`sqlite3_extended_errcode()`); [`ResultCode::primary`] gives the
    /// primary code. hipp-only refusals (a build without a feature, a
    /// file format hipp does not write) are `SQLITE_ERROR`.
    #[must_use]
    pub const fn result_code(&self) -> ResultCode {
        use ResultCode as C;
        match self {
            Error::BadMagic | Error::TruncatedHeader | Error::UnsupportedPageSize => C::NOTADB,
            Error::CorruptPage { .. }
            | Error::CorruptRecord
            | Error::BadVarint
            | Error::BadSerialType
            | Error::OverflowChainCycle
            | Error::PageOutOfRange { .. }
            | Error::CorruptJournal => C::CORRUPT,
            Error::Schema { kind } => kind.result_code(),
            Error::CacheExhausted | Error::ArenaExhausted { .. } => C::NOMEM,
            Error::OperationInFlight => C::MISUSE,
            #[cfg(feature = "params")]
            Error::BindIndexOutOfRange { .. } => C::RANGE,
            #[cfg(feature = "params")]
            Error::ResetRequired => C::MISUSE,
            #[cfg(feature = "wal")]
            Error::DatabaseBusy => C::BUSY,
            #[cfg(feature = "locking")]
            Error::BusySnapshot => C::BUSY_SNAPSHOT,
            Error::Storage(_) => C::IOERR,
            Error::UnsupportedEncoding
            | Error::WalUnsupported
            | Error::ReservedBytesUnsupported
            | Error::AutoVacuumUnsupported
            | Error::Unsupported
            | Error::Parse { .. }
            | Error::TransactionState { .. }
            | Error::NoClock => C::ERROR,
            #[cfg(feature = "vm")]
            Error::VmFallback => C::ERROR,
        }
    }

    /// The pin's message for this error (`sqlite3_errmsg()`), up to any
    /// object name it would add: `no such table` where the pin says
    /// `no such table: t`. hipp-only refusals name what is missing
    /// (`not supported by this build of hipp`). This is also what
    /// `Display` writes.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Error::BadMagic | Error::TruncatedHeader | Error::UnsupportedPageSize => {
                "file is not a database"
            }
            Error::CorruptPage { .. }
            | Error::CorruptRecord
            | Error::BadVarint
            | Error::BadSerialType
            | Error::OverflowChainCycle
            | Error::PageOutOfRange { .. }
            | Error::CorruptJournal => "database disk image is malformed",
            Error::UnsupportedEncoding => {
                "UTF-16 databases are not supported by this build of hipp"
            }
            Error::WalUnsupported => "WAL databases are not supported by this build of hipp",
            Error::ReservedBytesUnsupported => {
                "databases with reserved page bytes are read-only in hipp"
            }
            Error::AutoVacuumUnsupported => "auto-vacuum databases are read-only in hipp",
            Error::Unsupported => "not supported by this build of hipp",
            Error::Schema { kind } => kind.message(),
            Error::Parse { kind, .. } => kind.message(),
            Error::CacheExhausted | Error::ArenaExhausted { .. } => "out of memory",
            Error::OperationInFlight => "bad parameter or other API misuse",
            Error::TransactionState { nested: true } => {
                "cannot start a transaction within a transaction"
            }
            Error::TransactionState { nested: false } => "cannot commit - no transaction is active",
            Error::NoClock => "no clock configured for this connection",
            #[cfg(feature = "params")]
            Error::BindIndexOutOfRange { .. } => "column index out of range",
            #[cfg(feature = "params")]
            Error::ResetRequired => "bad parameter or other API misuse",
            #[cfg(feature = "wal")]
            Error::DatabaseBusy => "database is locked",
            #[cfg(feature = "locking")]
            Error::BusySnapshot => "database is locked",
            #[cfg(feature = "vm")]
            Error::VmFallback => "statement not covered by the bytecode VM",
            Error::Storage(_) => "disk I/O error",
        }
    }

    /// The pin's message, rendered with the SQL text the error came
    /// from: a parse error names the token at its offset as the pin
    /// does (`near "FROM": syntax error`, `unrecognized token: "1e"`,
    /// `incomplete input` when only blanks and comments are left).
    /// Other errors render as [`Error::message`]. `sql` must be the
    /// text that was prepared (the offset counts from its start).
    #[must_use]
    pub const fn message_in<'a>(&'a self, sql: &'a str) -> MessageIn<'a, E> {
        MessageIn { err: self, sql }
    }

    /// The byte offset into the prepared SQL that the pin's
    /// `sqlite3_error_offset()` would report, where hipp knows it: the
    /// start of the offending token of a parse error. `None` when the
    /// error has no position (or, for `incomplete input`, as the pin).
    #[must_use]
    pub fn error_offset(&self, sql: &str) -> Option<usize> {
        let Error::Parse { offset, kind } = self else {
            return None;
        };
        if *offset == Size::MAX {
            return None; // somewhere after what an error can say
        }
        let at = skip_blanks(sql.as_bytes(), offset.get());
        // (Of a token the pin's parser actions refuse, it has no place.)
        #[cfg(feature = "params")]
        if matches!(
            kind,
            ParseKind::VariableNumber | ParseKind::TooManyVariables
        ) || sql
            .as_bytes()
            .get(at..at + 2)
            .is_some_and(|t| t[0] == b'#' && t[1].is_ascii_digit())
        {
            return None;
        }
        #[cfg(feature = "window")]
        if *kind == ParseKind::UnsupportedFrame {
            return None;
        }
        let _ = kind;
        (at < sql.len()).then_some(at)
    }
}

impl<E> fmt::Display for Error<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl<E: fmt::Debug> core::error::Error for Error<E> {}

/// An [`Error`]'s message rendered with its SQL text
/// ([`Error::message_in`]).
pub struct MessageIn<'a, E> {
    err: &'a Error<E>,
    sql: &'a str,
}

impl<E> fmt::Display for MessageIn<'_, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Error::Parse { offset, kind } = self.err else {
            // (COMMIT and ROLLBACK share the variant; the pin words
            // them apart.)
            if matches!(self.err, Error::TransactionState { nested: false })
                && first_word_is(self.sql, b"rollback")
            {
                return f.write_str("cannot rollback - no transaction is active");
            }
            return f.write_str(self.err.message());
        };
        if *offset == Size::MAX {
            return f.write_str(kind.message()); // (see `error_offset`)
        }
        let bytes = self.sql.as_bytes();
        let at = skip_blanks(bytes, offset.get());
        let tok = self
            .sql
            .get(at..at + token_len(&bytes[at.min(bytes.len())..]))
            .unwrap_or("");
        match kind {
            ParseKind::UnexpectedToken
            | ParseKind::UnsupportedStatement
            | ParseKind::UnsupportedClause
            | ParseKind::TrailingInput
            | ParseKind::UnexpectedEof
            | ParseKind::InvalidLiteral
                if tok.is_empty() =>
            {
                f.write_str("incomplete input")
            }
            ParseKind::UnexpectedEof | ParseKind::InvalidLiteral => {
                write!(f, "unrecognized token: \"{tok}\"")
            }
            ParseKind::UnexpectedToken
            | ParseKind::UnsupportedStatement
            | ParseKind::UnsupportedClause
            | ParseKind::TrailingInput => write!(f, "near \"{tok}\": syntax error"),
            ParseKind::HexLiteralTooBig if is_hex(tok) => write!(f, "hex literal too big: {tok}"),
            _ => f.write_str(kind.message()),
        }
    }
}

/// Whether the first token of `sql` is `word` (lowercase), any case.
fn first_word_is(sql: &str, word: &[u8]) -> bool {
    let b = sql.as_bytes();
    let at = skip_blanks(b, 0);
    let tok = &b[at..at + token_len(&b[at..])];
    tok.eq_ignore_ascii_case(word)
}

fn is_hex(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() > 2 && b[0] == b'0' && (b[1] | 0x20) == b'x'
}

/// The first byte at or after `at` that is not a blank or inside a
/// comment (the pin's tokenizer drops both).
fn skip_blanks(s: &[u8], mut at: usize) -> usize {
    while at < s.len() {
        let rest = &s[at..];
        match rest[0] {
            b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' => at += 1,
            b'-' if rest.get(1) == Some(&b'-') => {
                at += rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            }
            b'/' if rest.get(1) == Some(&b'*') => {
                at += rest[2..]
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(rest.len(), |p| p + 4);
            }
            _ => break,
        }
    }
    at.min(s.len())
}

const fn id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// The length of the token that starts `s`, as the pin's
/// `sqlite3GetToken` measures it (an illegal token runs as far as the
/// pin's does). 0 for empty input.
fn token_len(s: &[u8]) -> usize {
    let Some(&c) = s.first() else {
        return 0;
    };
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    match c {
        b'-' => match (at(1), at(2)) {
            (b'>', b'>') => 3,
            (b'>', _) => 2,
            _ => 1,
        },
        b'<' => match at(1) {
            b'=' | b'>' | b'<' => 2,
            _ => 1,
        },
        b'>' => match at(1) {
            b'=' | b'>' => 2,
            _ => 1,
        },
        b'=' => 1 + usize::from(at(1) == b'='),
        b'!' => 1 + usize::from(at(1) == b'='),
        b'|' => 1 + usize::from(at(1) == b'|'),
        b'\'' | b'"' | b'`' => {
            let mut i = 1;
            while i < s.len() {
                if s[i] == c {
                    if at(i + 1) == c {
                        i += 2;
                        continue;
                    }
                    return i + 1;
                }
                i += 1;
            }
            s.len()
        }
        b'[' => s.iter().position(|&b| b == b']').map_or(s.len(), |p| p + 1),
        b'.' if !at(1).is_ascii_digit() => 1,
        b'0'..=b'9' | b'.' => {
            let mut i = 0;
            if c == b'0' && (at(1) | 0x20) == b'x' && at(2).is_ascii_hexdigit() {
                i = 2;
                while at(i).is_ascii_hexdigit() || (at(i) == b'_' && at(i + 1).is_ascii_hexdigit())
                {
                    i += 1;
                }
            } else {
                while at(i).is_ascii_digit() || (at(i) == b'_' && at(i + 1).is_ascii_digit()) {
                    i += 1;
                }
                if at(i) == b'.' {
                    i += 1;
                    while at(i).is_ascii_digit() || (at(i) == b'_' && at(i + 1).is_ascii_digit()) {
                        i += 1;
                    }
                }
                if (at(i) | 0x20) == b'e'
                    && (at(i + 1).is_ascii_digit()
                        || (matches!(at(i + 1), b'+' | b'-') && at(i + 2).is_ascii_digit()))
                {
                    i += 2;
                    while at(i).is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            while i < s.len() && id_char(s[i]) {
                i += 1;
            }
            i
        }
        b'?' => 1 + s[1..].iter().take_while(|b| b.is_ascii_digit()).count(),
        b':' | b'@' | b'$' | b'#' => {
            let word = |s: &[u8]| s.iter().take_while(|&&b| id_char(b)).count();
            let mut n = 1 + word(&s[1..]);
            // The TCL forms: `$a::b`, `$a(b)`, and the latter unclosed.
            if cfg!(feature = "error_text") {
                while at(n) == b':' && at(n + 1) == b':' {
                    n += 2 + word(&s[n + 2..]);
                }
                if n > 1 && at(n) == b'(' {
                    let end = |b: &u8| *b == b')' || b.is_ascii_whitespace();
                    n += s[n..].iter().take_while(|b| !end(b)).count();
                    n += usize::from(at(n) == b')');
                }
            }
            n
        }
        b'x' | b'X' if at(1) == b'\'' => {
            let mut i = 2;
            while at(i).is_ascii_hexdigit() {
                i += 1;
            }
            if at(i) != b'\'' || i % 2 == 1 {
                while i < s.len() && s[i] != b'\'' {
                    i += 1;
                }
            }
            if i < s.len() { i + 1 } else { i }
        }
        _ if id_char(c) => s.iter().take_while(|&&b| id_char(b)).count(),
        // One character, whole (a UTF-8 sequence is an identifier above).
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::ToString;

    type E = Error<()>;

    fn parse(offset: usize, kind: ParseKind) -> E {
        Error::Parse {
            offset: offset.into(),
            kind,
        }
    }

    #[test]
    fn numbers_read_like_numbers_and_stop_at_the_cap() {
        use crate::error::{PageNumber, Size};
        let e: E = Error::CorruptPage { page: 7.into() };
        assert_eq!(format!("{e:?}"), "CorruptPage { page: 7 }");
        assert!(matches!(e, Error::CorruptPage { page } if page == 7 && page.get() == 7));
        assert_eq!(Size::from(usize::MAX), Size::MAX);
        assert_eq!(PageNumber::from(u32::MAX), PageNumber::MAX);
        assert_eq!(Size::new(12).to_string(), "12");
        // A capped offset is no place in the text.
        let e = parse(usize::MAX, ParseKind::UnexpectedToken);
        assert_eq!(e.error_offset("SELECT ,"), None);
        assert_eq!(e.message_in("SELECT ,").to_string(), e.message());
    }

    #[test]
    fn result_codes_match_sqlite() {
        let unique: E = Error::Schema {
            kind: SchemaKind::UniqueViolation,
        };
        assert_eq!(unique.result_code().get(), 2067);
        assert_eq!(unique.result_code().primary(), ResultCode::CONSTRAINT);
        assert_eq!(unique.result_code().name(), "SQLITE_CONSTRAINT_UNIQUE");
        let nn: E = Error::Schema {
            kind: SchemaKind::NotNullViolation,
        };
        assert_eq!(nn.result_code().get(), 1299);
        let chk: E = Error::Schema {
            kind: SchemaKind::CheckViolation,
        };
        assert_eq!(chk.result_code().get(), 275);
        let pk: E = Error::Schema {
            kind: SchemaKind::DuplicateRowid,
        };
        assert_eq!(pk.result_code().get(), 1555);
        let strict: E = Error::Schema {
            kind: SchemaKind::StrictTypeViolation,
        };
        assert_eq!(strict.result_code().get(), 3091);
        assert_eq!(Error::<()>::BadMagic.result_code().get(), 26);
        assert_eq!(Error::<()>::CorruptRecord.result_code().get(), 11);
        assert_eq!(Error::Storage(()).result_code().get(), 10);
        assert_eq!(
            parse(0, ParseKind::UnexpectedToken).result_code(),
            ResultCode::ERROR
        );
        assert_eq!(
            ResultCode::CONSTRAINT_UNIQUE.description(),
            "constraint failed"
        );
        assert_eq!(
            ResultCode::CONSTRAINT_UNIQUE.to_string(),
            "SQLITE_CONSTRAINT_UNIQUE"
        );
    }

    #[test]
    fn display_is_the_pins_message() {
        let e: E = Error::Schema {
            kind: SchemaKind::UnknownTable,
        };
        assert_eq!(e.to_string(), "no such table");
        let e: E = Error::Schema {
            kind: SchemaKind::IntegerOverflow,
        };
        assert_eq!(e.to_string(), "integer overflow");
        assert_eq!(Error::<()>::BadMagic.to_string(), "file is not a database");
        assert_eq!(
            Error::<()>::TransactionState { nested: true }.to_string(),
            "cannot start a transaction within a transaction"
        );
    }

    #[test]
    fn parse_errors_name_the_token() {
        let near = |sql: &str, off, kind| format!("{}", parse(off, kind).message_in(sql));
        assert_eq!(
            near("SELEC 1;", 0, ParseKind::UnsupportedStatement),
            "near \"SELEC\": syntax error"
        );
        assert_eq!(
            near("SELECT 1 FROM;", 13, ParseKind::UnexpectedToken),
            "near \";\": syntax error"
        );
        assert_eq!(
            near("SELECT (1", 9, ParseKind::UnexpectedToken),
            "incomplete input"
        );
        assert_eq!(
            near("SELECT 1 FROM  -- c", 13, ParseKind::UnexpectedToken),
            "incomplete input"
        );
        assert_eq!(
            near("SELECT 'abc", 7, ParseKind::UnexpectedEof),
            "unrecognized token: \"'abc\""
        );
        assert_eq!(
            near("SELECT 1e;", 7, ParseKind::InvalidLiteral),
            "unrecognized token: \"1e\""
        );
        assert_eq!(
            near("SELECT x'0';", 7, ParseKind::InvalidLiteral),
            "unrecognized token: \"x'0'\""
        );
        assert_eq!(
            near("SELECT a <> b", 9, ParseKind::UnexpectedToken),
            "near \"<>\": syntax error"
        );
        assert_eq!(
            near("SELECT \"a\"\"b\" x", 7, ParseKind::UnexpectedToken),
            "near \"\"a\"\"b\"\": syntax error"
        );
        assert_eq!(
            near("SELECT 0x1F_FF z", 7, ParseKind::UnexpectedToken),
            "near \"0x1F_FF\": syntax error"
        );
        assert_eq!(
            near("x /* c */ y", 1, ParseKind::UnexpectedToken),
            "near \"y\": syntax error"
        );
        assert_eq!(
            near(
                "SELECT 0x1ffffffffffffffffff;",
                7,
                ParseKind::HexLiteralTooBig
            ),
            "hex literal too big: 0x1ffffffffffffffffff"
        );
        // An offset past the end, or mid-character, never panics.
        assert_eq!(
            near("SELECT", 99, ParseKind::UnexpectedToken),
            "incomplete input"
        );
        assert_eq!(near("é", 1, ParseKind::UnexpectedToken), "incomplete input");
    }

    #[test]
    fn error_offset_is_the_tokens() {
        assert_eq!(
            parse(13, ParseKind::UnexpectedToken).error_offset("SELECT 1 FROM;"),
            Some(13)
        );
        assert_eq!(
            parse(8, ParseKind::UnexpectedToken).error_offset("SELECT 1   ;"),
            Some(11)
        );
        assert_eq!(
            parse(9, ParseKind::UnexpectedToken).error_offset("SELECT (1"),
            None
        );
        let e: E = Error::Schema {
            kind: SchemaKind::UnknownTable,
        };
        assert_eq!(e.error_offset("SELECT * FROM t"), None);
    }

    #[test]
    fn token_len_is_total() {
        for s in [
            "", "'", "\"", "[", "x'", "0x", "1e+", "?", ":", "-", "/*", "é", "$a(", "$a::", "@a:",
            "$a(b c",
        ] {
            let n = token_len(s.as_bytes());
            assert!(n <= s.len(), "{s:?}");
        }
    }
}
