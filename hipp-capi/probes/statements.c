/* Preparing, binding, stepping, converting and finishing statements. */
#include "probe.h"

static int freed;
static void on_free(void *p) {
  freed++;
  (void)p;
}

static void expanded(sqlite3_stmt *s) {
  char *z = sqlite3_expanded_sql(s);
  printf("expanded %s\n", show(z));
  sqlite3_free(z);
}

static void bindings(sqlite3 *db) {
  sqlite3_stmt *s = prep(db, "SELECT ?, ?5, :name, @at, $dollar, ?2, ?");
  char text[] = "caf\xc3\xa9";
  int i;
  INT(sqlite3_bind_parameter_count(s));
  for (i = 0; i <= 11; i++) STR(sqlite3_bind_parameter_name(s, i));
  INT(sqlite3_bind_parameter_index(s, ":name"));
  INT(sqlite3_bind_parameter_index(s, "name"));
  INT(sqlite3_bind_parameter_index(s, "@at"));
  INT(sqlite3_bind_parameter_index(s, "$dollar"));
  INT(sqlite3_bind_parameter_index(s, "?5"));
  INT(sqlite3_bind_parameter_index(s, 0));
  RC(sqlite3_bind_int(s, 1, -7));
  RC(sqlite3_bind_text(s, 5, text, -1, SQLITE_TRANSIENT));
  text[0] = 'X';
  RC(sqlite3_bind_double(s, 6, 0.1));
  RC(sqlite3_bind_blob(s, 7, "a\0b", 3, SQLITE_STATIC));
  RC(sqlite3_bind_int64(s, 8, 9223372036854775807LL));
  RC(sqlite3_bind_zeroblob(s, 2, 4));
  RC(sqlite3_bind_null(s, 9));
  TRY(db, sqlite3_bind_int(s, 0, 1));
  TRY(db, sqlite3_bind_int(s, 10, 1));
  TRY(db, sqlite3_bind_int(s, -1, 1));
  expanded(s);
  walk(s);
  TRY(db, sqlite3_bind_int(s, 1, 1));
  RC(sqlite3_reset(s));
  /* (When the destructor runs is SQLite's to choose: look at the end.) */
  RC(sqlite3_bind_text(s, 1, "it's", 4, on_free));
  expanded(s);
  RC(sqlite3_clear_bindings(s));
  expanded(s);
  RC(sqlite3_bind_text(s, 1, 0, 5, SQLITE_STATIC));
  RC(sqlite3_bind_blob(s, 2, "", 0, SQLITE_STATIC));
  RC(sqlite3_bind_text(s, 5, "", 0, SQLITE_STATIC));
  RC(sqlite3_bind_text64(s, 6, "a\0b\0c", 5, SQLITE_STATIC, SQLITE_UTF16LE));
  RC(sqlite3_bind_text64(s, 7, "\0a\0b", 4, SQLITE_STATIC, SQLITE_UTF16BE));
  RC(sqlite3_bind_blob64(s, 8, "xyz", 2, SQLITE_STATIC));
  RC(sqlite3_bind_zeroblob64(s, 9, 2));
  expanded(s);
  walk(s);
  RC(sqlite3_finalize(s));
  RC(sqlite3_bind_int(0, 1, 1));
  RC(sqlite3_bind_text(0, 1, "x", 1, on_free));
  INT(freed);
}

static void conversions(sqlite3 *db) {
  static const char *const e[] = {
      "12", "-1.5", "'12abc'", "' 7.9e1 '", "'x'", "x'313233'", "NULL", "9e18",
      "1e19", "-1e300", "3000000000", "''", "x''", "1.0", "0.1+0.2", "1e15",
      "'0x10'", "'9223372036854775808'", "123456789012345678"};
  unsigned i;
  for (i = 0; i < sizeof e / sizeof *e; i++) {
    char sql[200];
    sqlite3_stmt *s;
    sqlite3_value *v;
    snprintf(sql, sizeof sql, "SELECT %s", e[i]);
    s = prep(db, sql);
    sqlite3_step(s);
    printf("%s: type %d int %d int64 %lld double %.17g", e[i], sqlite3_column_type(s, 0),
           sqlite3_column_int(s, 0), (long long)sqlite3_column_int64(s, 0),
           sqlite3_column_double(s, 0));
    v = sqlite3_value_dup(sqlite3_column_value(s, 0));
    printf(" text %s", show((const char *)sqlite3_column_text(s, 0)));
    printf(" bytes %d", sqlite3_column_bytes(s, 0));
    printf(" blob %d", sqlite3_column_blob(s, 0) != 0);
    printf(" numeric %d subtype %d", sqlite3_value_numeric_type(v), (int)sqlite3_value_subtype(v));
    printf(" then %s\n", show((const char *)sqlite3_value_text(v)));
    sqlite3_value_free(v);
    sqlite3_finalize(s);
  }
}

static void ranges(sqlite3 *db) {
  sqlite3_stmt *s = prep(db, "SELECT 1, 'two'");
  INT(sqlite3_column_count(s));
  INT(sqlite3_data_count(s));
  TRY(db, sqlite3_column_int(s, 0));
  TRY(db, sqlite3_step(s));
  INT(sqlite3_data_count(s));
  INT(sqlite3_stmt_busy(s));
  TRY(db, sqlite3_column_type(s, 2));
  TRY(db, sqlite3_column_type(s, -1));
  STR(sqlite3_column_text(s, 5));
  STR(sqlite3_column_name(s, 0));
  STR(sqlite3_column_name(s, 2));
  STR(sqlite3_column_name(s, -1));
  STR(sqlite3_column_decltype(s, 0));
  TRY(db, sqlite3_step(s));
  INT(sqlite3_data_count(s));
  INT(sqlite3_stmt_busy(s));
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_reset(s));
  TRY(db, sqlite3_reset(s));
  TRY(db, sqlite3_finalize(s));
  RC(sqlite3_finalize(0));
  RC(sqlite3_reset(0));
  RC(sqlite3_step(0));
  INT(sqlite3_column_count(0));
  INT(sqlite3_data_count(0));
  INT(sqlite3_stmt_busy(0));
  INT(sqlite3_stmt_readonly(0));
  STR(sqlite3_sql(0));
}

static void tails(sqlite3 *db) {
  static const char *const sql[] = {
      "SELECT 1; SELECT 2", "  SELECT 1  ", "", "   ", "-- only a comment\n",
      ";", ";;  SELECT 3;x", "/* c */ SELECT 4 /* d */ ; tail",
      "CREATE TRIGGER t1 AFTER INSERT ON t BEGIN SELECT 1; SELECT 2; END; rest",
      "SELECT ';' ; z", "SELECT 1 -- end"};
  unsigned i;
  for (i = 0; i < sizeof sql / sizeof *sql; i++) {
    sqlite3_stmt *s = (sqlite3_stmt *)1;
    const char *tail = "unset";
    int rc = sqlite3_prepare_v2(db, sql[i], -1, &s, &tail);
    printf("[%s] => %d stmt %d tail [%s] sql [%s]\n", sql[i], rc, s != 0, tail,
           show(sqlite3_sql(s)));
    sqlite3_finalize(s);
  }
  {
    sqlite3_stmt *s = 0;
    const char *tail = 0;
    const char *z = "SELECT 12345";
    RC(sqlite3_prepare_v2(db, z, 10, &s, &tail));
    INT(tail - z);
    STR(sqlite3_sql(s));
    walk(s);
    sqlite3_finalize(s);
    RC(sqlite3_prepare_v2(db, z, 0, &s, &tail));
    INT(s == 0);
    RC(sqlite3_prepare_v2(db, 0, -1, &s, &tail));
    RC(sqlite3_prepare_v3(db, z, -1, SQLITE_PREPARE_PERSISTENT, &s, 0));
    walk(s);
    sqlite3_finalize(s);
    RC(sqlite3_prepare_v2(0, z, -1, &s, &tail));
  }
}

static void errors(sqlite3 *db) {
  static const char *const sql[] = {
      "SELEC 1", "SELECT nosuch FROM t", "SELECT * FROM nosuch",
      "SELECT nofunc(1)", "SELECT 1 +",
      "SELECT 'abc", "  SELECT x FROM t WHERE nosuch=1",
      "DROP TABLE nosuch", "SELECT (1", "SELECT abs()", "UPDATE t SET q=1",
      "PRAGMA table_info(t); SELECT nope"};
  unsigned i;
  for (i = 0; i < sizeof sql / sizeof *sql; i++) {
    sqlite3_stmt *s = (sqlite3_stmt *)1;
    printf("[%s]\n", sql[i]);
    TRY(db, sqlite3_prepare_v2(db, sql[i], -1, &s, 0));
    INT(s == 0);
    sqlite3_finalize(s);
  }
}

static void failing(sqlite3 *db) {
  sqlite3_stmt *s;
  run(db, "CREATE TABLE u(a INTEGER PRIMARY KEY, b UNIQUE, c NOT NULL, CHECK(b<>9))");
  run(db, "INSERT INTO u VALUES(1,1,1),(2,2,2)");
  s = prep(db, "INSERT INTO u VALUES(?,?,?)");
  sqlite3_bind_int(s, 1, 1);
  sqlite3_bind_int(s, 2, 5);
  sqlite3_bind_int(s, 3, 5);
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_reset(s));
  TRY(db, sqlite3_reset(s));
  sqlite3_bind_int(s, 1, 3);
  sqlite3_bind_int(s, 2, 1);
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_reset(s));
  sqlite3_bind_int(s, 2, 9);
  TRY(db, sqlite3_step(s));
  sqlite3_reset(s);
  sqlite3_bind_int(s, 2, 6);
  sqlite3_bind_null(s, 3);
  TRY(db, sqlite3_step(s));
  RC(sqlite3_extended_result_codes(db, 1));
  TRY(db, sqlite3_finalize(s));
  TRY(db, sqlite3_exec(db, "INSERT INTO u VALUES(1,8,8)", 0, 0, 0));
  RC(sqlite3_extended_result_codes(db, 0));
  INT(sqlite3_changes(db));
  run(db, "SELECT abs(-9223372036854775808)");
  run(db, "SELECT * FROM u; SELECT nosuch; SELECT 1");
  /* The older interface says only SQLITE_ERROR until the reset. */
  RC(sqlite3_prepare(db, "INSERT INTO u VALUES(1,8,8)", -1, &s, 0));
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_reset(s));
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_finalize(s));
  TRY(db, sqlite3_set_errmsg(db, 19, "mine"));
  TRY(db, sqlite3_set_errmsg(db, 5, 0));
}

static void moves(sqlite3 *db) {
  sqlite3_stmt *a = prep(db, "SELECT ?1, ?2");
  sqlite3_stmt *b = prep(db, "SELECT ?2 + ?1");
  sqlite3_stmt *c = prep(db, "SELECT ?1");
  sqlite3_bind_int(a, 1, 40);
  sqlite3_bind_int(a, 2, 2);
  RC(sqlite3_transfer_bindings(a, b));
  RC(sqlite3_transfer_bindings(a, c));
  walk(a);
  walk(b);
  sqlite3_step(a);
  sqlite3_reset(a);
  sqlite3_step(b);
  RC(sqlite3_bind_value(a, 1, sqlite3_column_value(b, 0)));
  walk(a);
  RC(sqlite3_expired(a));
  sqlite3_finalize(a);
  sqlite3_finalize(b);
  sqlite3_finalize(c);
}

int main(void) {
  sqlite3 *db = open_db(":memory:");
  run(db, "CREATE TABLE t(x, y TEXT)");
  bindings(db);
  conversions(db);
  ranges(db);
  tails(db);
  errors(db);
  failing(db);
  moves(db);
  RC(sqlite3_close(db));
  return 0;
}
