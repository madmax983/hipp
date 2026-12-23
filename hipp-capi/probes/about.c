/* What the interface tells about statements, tables and itself. */
#include "probe.h"

static void columns(sqlite3 *db) {
  static const char *const sql[] = {
      "SELECT a, b AS bee, a+1, c FROM t", "SELECT * FROM t", "SELECT rowid, * FROM t",
      "SELECT t.a, \"c\" FROM t", "SELECT count(*), max(b) FROM t",
      "SELECT x.a FROM (SELECT a FROM t) x", "SELECT * FROM v",
      "INSERT INTO t(a) VALUES(?1) RETURNING a, b AS q, ?1", "INSERT INTO t(a) VALUES(1)",
      "VALUES(1,2)", "PRAGMA table_info(t)", "PRAGMA foreign_keys", "PRAGMA foreign_keys=0",
      "EXPLAIN QUERY PLAN SELECT * FROM t", "SELECT a FROM t WHERE a=?1 AND b=?2",
      "WITH q(z) AS (SELECT b FROM t WHERE a>?) SELECT z FROM q",
      "UPDATE t SET b=? WHERE a=? RETURNING *", "SELECT (SELECT c FROM t)", "BEGIN", "COMMIT"};
  unsigned i;
  int k;
  for (i = 0; i < sizeof sql / sizeof *sql; i++) {
    sqlite3_stmt *s = prep(db, sql[i]);
    printf("[%s] columns %d readonly %d explain %d\n", sql[i], sqlite3_column_count(s),
           sqlite3_stmt_readonly(s), sqlite3_stmt_isexplain(s));
    for (k = 0; k < sqlite3_column_count(s); k++) {
      printf("  %s: %s\n", show(sqlite3_column_name(s, k)), show(sqlite3_column_decltype(s, k)));
    }
    sqlite3_finalize(s);
  }
}

static void readonly(sqlite3 *db) {
  static const char *const sql[] = {
      "SELECT 1", "VALUES(1)", "INSERT INTO t DEFAULT VALUES", "UPDATE t SET a=1",
      "DELETE FROM t", "REPLACE INTO t(a) VALUES(1)", "CREATE TABLE n(a)",
      "CREATE TABLE IF NOT EXISTS t(a)", "DROP TABLE t", "ALTER TABLE t RENAME TO u",
      "BEGIN", "BEGIN DEFERRED", "BEGIN IMMEDIATE", "BEGIN EXCLUSIVE", "COMMIT", "END",
      "ROLLBACK", "SAVEPOINT a", "RELEASE a", "ROLLBACK TO a", "VACUUM", "ANALYZE",
      "REINDEX", "ATTACH ':memory:' AS z", "DETACH z", "PRAGMA user_version",
      "PRAGMA user_version=3", "PRAGMA main.user_version(3)", "PRAGMA application_id",
      "PRAGMA application_id=1", "PRAGMA journal_mode", "PRAGMA journal_mode=delete",
      "PRAGMA cache_size=5", "PRAGMA foreign_keys=1", "PRAGMA table_info(t)",
      "PRAGMA wal_checkpoint", "PRAGMA integrity_check", "PRAGMA page_size=512",
      "PRAGMA auto_vacuum=1", "PRAGMA encoding", "PRAGMA synchronous=1",
      "WITH a AS (SELECT 1) SELECT * FROM a", "WITH a AS (SELECT 1) INSERT INTO t(a) SELECT * FROM a",
      "WITH a AS (SELECT 1) DELETE FROM t", "EXPLAIN QUERY PLAN DELETE FROM t",
      "CREATE TEMP TABLE tt(a)", "PRAGMA incremental_vacuum", "PRAGMA optimize",
      "PRAGMA locking_mode", "PRAGMA journal_size_limit=5", "PRAGMA schema_version"};
  unsigned i;
  for (i = 0; i < sizeof sql / sizeof *sql; i++) {
    sqlite3_stmt *s = prep(db, sql[i]);
    printf("%d %s\n", sqlite3_stmt_readonly(s), sql[i]);
    sqlite3_finalize(s);
  }
}

static void explains(sqlite3 *db) {
  sqlite3_stmt *s = prep(db, "SELECT a FROM t WHERE a=?");
  sqlite3_bind_int(s, 1, 1);
  RC(sqlite3_stmt_explain(s, 2));
  INT(sqlite3_stmt_isexplain(s));
  INT(sqlite3_column_count(s));
  STR(sqlite3_column_name(s, 3));
  sqlite3_step(s);
  STR(sqlite3_column_text(s, 3));
  RC(sqlite3_stmt_explain(s, 0));
  sqlite3_reset(s);
  RC(sqlite3_stmt_explain(s, 3));
  RC(sqlite3_stmt_explain(s, 0));
  INT(sqlite3_column_count(s));
  STR(sqlite3_column_name(s, 0));
  STR(sqlite3_sql(s));
  walk(s);
  sqlite3_finalize(s);
  s = prep(db, "EXPLAIN QUERY PLAN SELECT a FROM t");
  RC(sqlite3_stmt_explain(s, 0));
  INT(sqlite3_column_count(s));
  sqlite3_finalize(s);
}

static void metadata(sqlite3 *db) {
  static const char *const col[][3] = {
      {0, "t", "a"}, {0, "T", "B"}, {"main", "t", "c"}, {0, "t", "rowid"}, {0, "t", "nosuch"},
      {0, "nosuch", "a"}, {0, "v", "a"}, {"temp", "t", "a"}, {"other", "t", "a"}, {0, "w", "k"},
      {0, "w", "rowid"}, {0, "w", "v"}, {0, "t", 0}, {0, "nosuch", 0}, {0, "au", "id"},
      {0, "au", "oid"}, {0, "plain", "rowid"}, {0, "plain", "p"}, {"temp", "tt", "z"}, {0, "tt", "z"}};
  unsigned i;
  run(db, "CREATE TABLE w(k TEXT PRIMARY KEY, v INT NOT NULL) WITHOUT ROWID");
  run(db, "CREATE TABLE au(id INTEGER PRIMARY KEY AUTOINCREMENT, x)");
  run(db, "CREATE TABLE plain(p)");
  run(db, "CREATE TEMP TABLE tt(z DATE COLLATE rtrim)");
  for (i = 0; i < sizeof col / sizeof *col; i++) {
    const char *type = "unset", *coll = "unset";
    int nn = -1, pk = -1, ai = -1;
    int rc = sqlite3_table_column_metadata(db, col[i][0], col[i][1], col[i][2], &type, &coll, &nn,
                                           &pk, &ai);
    printf("%s.%s.%s => %d type %s coll %s notnull %d pk %d autoinc %d\n", show(col[i][0]),
           col[i][1], show(col[i][2]), rc, show(type), show(coll), nn, pk, ai);
    ERR(db);
  }
  RC(sqlite3_table_column_metadata(db, 0, "t", "a", 0, 0, 0, 0, 0));
}

static void config(sqlite3 *db) {
  static const int flags[] = {1002, 1003, 1004, 1005, 1006, 1007, 1008, 1009, 1011,
                              1012, 1013, 1014, 1015, 1016, 1017, 1018, 1020, 1021, 1022};
  unsigned i;
  int v, id;
  run(db, "PRAGMA foreign_keys=0");
  for (i = 0; i < sizeof flags / sizeof *flags; i++) {
    v = -5;
    printf("db_config %d => %d", flags[i], sqlite3_db_config(db, flags[i], -1, &v));
    printf(" %d\n", v);
  }
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_ENABLE_FKEY, 1, &v));
  INT(v);
  run(db, "PRAGMA foreign_keys");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_ENABLE_FKEY, 0, 0));
  run(db, "PRAGMA foreign_keys");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_LEGACY_ALTER_TABLE, 1, &v));
  INT(v);
  run(db, "PRAGMA legacy_alter_table");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_LEGACY_ALTER_TABLE, 0, 0));
  run(db, "CREATE VIEW unsafe AS SELECT * FROM pragma_user_version");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0, &v));
  INT(v);
  run(db, "PRAGMA trusted_schema");
  run(db, "SELECT * FROM unsafe");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 1, 0));
  run(db, "SELECT * FROM unsafe");
  run(db, "DROP VIEW unsafe");
  run(db, "CREATE TABLE counted(a)");
  run(db, "PRAGMA count_changes = 1");
  run(db, "INSERT INTO counted VALUES (1), (2)");
  run(db, "PRAGMA count_changes = 0");
  run(db, "DROP TABLE counted");
  RC(sqlite3_db_config(db, 999, 0, &v));
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_MAINDBNAME, "chief"));
  STR(sqlite3_db_name(db, 0));
  INT(sqlite3_db_readonly(db, "chief"));
  INT(sqlite3_db_readonly(db, "main"));
  INT(sqlite3_db_readonly(db, "nosuch"));
  for (id = -1; id <= 15; id++) {
    printf("limit %d: %d", id, sqlite3_limit(db, id, -1));
    printf(" %d", sqlite3_limit(db, id, id == 11 ? 3 : 100));
    printf(" %d\n", sqlite3_limit(db, id, 2147483647));
  }
  sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 20);
  run(db, "SELECT 1");
  run(db, "SELECT 1, 2, 3, 4, 5, 6, 7");
  sqlite3_limit(db, SQLITE_LIMIT_SQL_LENGTH, 1000000);
  sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 0);
  INT(sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 40));
  {
    sqlite3_stmt *s = prep(db, "SELECT ?");
    TRY(db, sqlite3_bind_zeroblob64(s, 1, 41));
    TRY(db, sqlite3_bind_text(s, 1, "12345678901234567890123456789012345678901", -1, 0));
    sqlite3_finalize(s);
  }
  sqlite3_limit(db, SQLITE_LIMIT_LENGTH, 1000000000);
}

static void library(void) {
  static const char *const text[] = {
      "", "SELECT 1", "SELECT 1;", "SELECT ';", "SELECT 1; -- c", "/* open",
      "CREATE TRIGGER a BEGIN SELECT 1;", "CREATE TRIGGER a BEGIN SELECT 1; END;",
      "EXPLAIN CREATE TEMP TRIGGER a BEGIN SELECT 1; END", ";", " ; "};
  static const int codes[] = {0, 1, 2, 5, 9, 11, 14, 19, 22, 24, 26, 27, 29, 99, 100, 101, 516, 1299, -1};
  unsigned i;
  STR(sqlite3_libversion());
  INT(sqlite3_libversion_number());
  STR(sqlite3_sourceid());
  STR(sqlite3_version);
  INT(sqlite3_threadsafe());
  for (i = 0; i < sizeof text / sizeof *text; i++)
    printf("complete [%s] %d %lld\n", text[i], sqlite3_complete(text[i]),
           (long long)sqlite3_incomplete(text[i]));
  for (i = 0; i < sizeof codes / sizeof *codes; i++)
    printf("errstr %d %s\n", codes[i], sqlite3_errstr(codes[i]));
  INT(sqlite3_keyword_count());
  for (i = 0; (int)i < sqlite3_keyword_count(); i++) {
    const char *z = 0;
    int n = 0;
    int rc = sqlite3_keyword_name((int)i, &z, &n);
    printf("%d %.*s\n", rc, n, z);
  }
  INT(sqlite3_keyword_check("select", 6));
  INT(sqlite3_keyword_check("selects", 7));
  INT(sqlite3_stricmp("aBc", "AbC"));
  INT(sqlite3_stricmp("a", "B"));
  INT(sqlite3_stricmp(0, 0) == 0);
  INT(sqlite3_strnicmp("abX", "ABy", 2));
  INT(sqlite3_strglob("*.[ch]", "a.c"));
  INT(sqlite3_strglob("*.[ch]", "a.x"));
  INT(sqlite3_strlike("a%C_", "abbcd", 0));
  INT(sqlite3_strlike("a!%", "a%", '!'));
  INT(sqlite3_strlike("a!%", "ab", '!'));
  INT(sqlite3_compileoption_used("THREADSAFE=1"));
  INT(sqlite3_compileoption_used("SQLITE_THREADSAFE"));
  INT(sqlite3_compileoption_used("THREADSAFE=9"));
  INT(sqlite3_sleep(1));
}

static void settings(void) {
  RC(sqlite3_config(SQLITE_CONFIG_SERIALIZED));
  RC(sqlite3_config(SQLITE_CONFIG_URI, 1));
  RC(sqlite3_config(SQLITE_CONFIG_URI, 0));
  RC(sqlite3_initialize());
  RC(sqlite3_config(SQLITE_CONFIG_URI, 1));
  RC(sqlite3_shutdown());
}

int main(void) {
  sqlite3 *db;
  settings();
  library();
  db = open_db(":memory:");
  run(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b VARCHAR(10) COLLATE nocase, c NOT NULL DEFAULT 1)");
  run(db, "CREATE INDEX ti ON t(b)");
  run(db, "CREATE VIEW v AS SELECT a, b AS name FROM t");
  columns(db);
  readonly(db);
  explains(db);
  metadata(db);
  config(db);
  RC(sqlite3_close(db));
  return 0;
}
