/* Many statements on one connection, callbacks, transactions, closing. */
#include "probe.h"

static int stop_at;
static int until(void *arg, int n, char **v, char **names) {
  print_row(arg, n, v, names);
  return --stop_at == 0;
}

static void several(sqlite3 *db) {
  sqlite3_stmt *a, *b, *w, *s;
  int n = 0;
  run(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b)");
  run(db, "INSERT INTO t VALUES(1,'one'),(2,'two'),(3,'three'),(4,'four')");
  a = prep(db, "SELECT a, b FROM t ORDER BY a");
  b = prep(db, "SELECT count(*) FROM t WHERE a < ?");
  w = prep(db, "UPDATE t SET b = b || '!' WHERE a = ?");
  for (s = 0; (s = sqlite3_next_stmt(db, s)) != 0;) printf("next: %s\n", sqlite3_sql(s));
  /* Three statements in turn, one of them writing under the first. */
  while (sqlite3_step(a) == SQLITE_ROW) {
    int k = sqlite3_column_int(a, 0);
    sqlite3_reset(b);
    sqlite3_bind_int(b, 1, k);
    sqlite3_step(b);
    printf("%d %s: %d before\n", k, sqlite3_column_text(a, 1), sqlite3_column_int(b, 0));
    sqlite3_reset(w);
    sqlite3_bind_int(w, 1, k);
    RC(sqlite3_step(w));
    INT(sqlite3_changes(db));
    /* Still the row that was read. */
    STR(sqlite3_column_text(a, 1));
    n++;
  }
  INT(n);
  INT(sqlite3_total_changes(db));
  run(db, "SELECT * FROM t");
  sqlite3_reset(a);
  sqlite3_step(a);
  sqlite3_reset(w);
  TRY(db, sqlite3_exec(db, "DROP TABLE t", 0, 0, 0));
  TRY(db, sqlite3_exec(db, "VACUUM", 0, 0, 0));
  RC(sqlite3_close(db));
  ERR(db);
  sqlite3_reset(a);
  sqlite3_reset(b);
  INT(sqlite3_db_handle(a) == db);
  run(db, "ALTER TABLE t ADD COLUMN c DEFAULT 7");
  walk(b);
  sqlite3_finalize(a);
  sqlite3_finalize(b);
  sqlite3_finalize(w);
  a = prep(db, "SELECT * FROM t WHERE a=1");
  run(db, "ALTER TABLE t ADD COLUMN d DEFAULT 8");
  INT(sqlite3_column_count(a));
  sqlite3_step(a);
  INT(sqlite3_column_count(a));
  STR(sqlite3_column_name(a, 3));
  sqlite3_finalize(a);
}

static void transactions(sqlite3 *db) {
  sqlite3_stmt *s;
  INT(sqlite3_get_autocommit(db));
  INT(sqlite3_txn_state(db, 0));
  run(db, "BEGIN");
  INT(sqlite3_get_autocommit(db));
  INT(sqlite3_txn_state(db, "main"));
  run(db, "INSERT INTO t(a) VALUES(10)");
  INT(sqlite3_last_insert_rowid(db));
  INT(sqlite3_txn_state(db, "main"));
  INT(sqlite3_txn_state(db, "temp"));
  INT(sqlite3_txn_state(db, "nosuch"));
  run(db, "ROLLBACK");
  INT(sqlite3_get_autocommit(db));
  INT(sqlite3_txn_state(db, 0));
  s = prep(db, "SELECT a FROM t");
  sqlite3_step(s);
  INT(sqlite3_txn_state(db, 0));
  sqlite3_finalize(s);
  INT(sqlite3_txn_state(db, 0));
  sqlite3_set_last_insert_rowid(db, 77);
  INT(sqlite3_last_insert_rowid(db));
  run(db, "SELECT last_insert_rowid()");
  run(db, "COMMIT");
  s = prep(db, "INSERT INTO t(a) VALUES(20),(21) RETURNING a");
  RC(sqlite3_step(s));
  walk(s);
  sqlite3_finalize(s);
  run(db, "BEGIN");
  s = prep(db, "INSERT INTO t(a) VALUES(30),(31) RETURNING a");
  RC(sqlite3_step(s));
  TRY(db, sqlite3_exec(db, "COMMIT", 0, 0, 0));
  TRY(db, sqlite3_exec(db, "SAVEPOINT s", 0, 0, 0));
  walk(s);
  sqlite3_finalize(s);
  run(db, "ROLLBACK");
  run(db, "SELECT a FROM t WHERE a>=10");
}

static void exec(sqlite3 *db) {
  char *err = 0;
  char **table;
  int rows, cols, i;
  stop_at = 2;
  RC(sqlite3_exec(db, "SELECT a FROM t; SELECT 5", until, 0, &err));
  STR(err);
  ERR(db);
  sqlite3_free(err);
  RC(sqlite3_exec(db, 0, 0, 0, &err));
  STR(err);
  RC(sqlite3_exec(db, "SELECT 1; ; -- x\n SELECT 2", until, 0, 0));
  RC(sqlite3_get_table(db, "SELECT a, b FROM t WHERE a<3; SELECT 8, NULL", &table, &rows, &cols, &err));
  INT(rows);
  INT(cols);
  for (i = 0; i < (rows + 1) * cols; i++) printf("  %s\n", show(table[i]));
  sqlite3_free_table(table);
  RC(sqlite3_get_table(db, "SELECT 1; SELECT 1, 2", &table, &rows, &cols, &err));
  STR(err);
  INT(table == 0);
  sqlite3_free(err);
  RC(sqlite3_get_table(db, "SELECT a FROM t WHERE 0", &table, &rows, &cols, 0));
  INT(rows);
  INT(cols);
  sqlite3_free_table(table);
  RC(sqlite3_get_table(db, "nonsense", &table, &rows, &cols, &err));
  STR(err);
  sqlite3_free(err);
}

static int events(unsigned kind, void *arg, void *p, void *x) {
  switch (kind) {
    case SQLITE_TRACE_STMT:
      printf("  %s stmt [%s] of [%s]\n", (char *)arg, (char *)x, sqlite3_sql(p));
      break;
    case SQLITE_TRACE_PROFILE:
      printf("  %s profile [%s] %d\n", (char *)arg, sqlite3_sql(p), *(sqlite3_int64 *)x >= 0);
      break;
    case SQLITE_TRACE_ROW:
      printf("  %s row %d\n", (char *)arg, sqlite3_column_int(p, 0));
      break;
    case SQLITE_TRACE_CLOSE:
      printf("  %s close\n", (char *)arg);
      break;
  }
  return 0;
}
static void old_trace(void *arg, const char *sql) { printf("  %s [%s]\n", (char *)arg, sql); }
static void old_profile(void *arg, const char *sql, sqlite3_uint64 ns) {
  printf("  %s profile [%s]\n", (char *)arg, sql);
  (void)ns;
}

static void tracing(sqlite3 *db) {
  sqlite3_stmt *s;
  RC(sqlite3_trace_v2(db, 15, events, "v2"));
  s = prep(db, "SELECT a FROM t WHERE a<?");
  sqlite3_bind_int(s, 1, 3);
  walk(s);
  sqlite3_reset(s);
  sqlite3_step(s);
  sqlite3_reset(s);
  run(db, "EXPLAIN QUERY PLAN SELECT 1");
  run(db, "SELECT nosuch");
  STR(sqlite3_trace(db, old_trace, "old"));
  walk(s);
  STR(sqlite3_profile(db, old_profile, "prof"));
  walk(s);
  sqlite3_finalize(s);
  STR(sqlite3_trace(db, 0, 0));
  STR(sqlite3_profile(db, 0, 0));
  run(db, "SELECT 1");
  RC(sqlite3_trace_v2(db, SQLITE_TRACE_CLOSE, events, "v2"));
}

static int calls, limit;
static int progress(void *arg) {
  (void)arg;
  calls++;
  return limit && calls >= limit;
}

static void stopping(sqlite3 *db) {
  sqlite3_stmt *s;
  int rc = 0, n = 0;
  run(db, "CREATE TABLE big(x, pad)");
  run(db, "WITH c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<4000) INSERT INTO big SELECT i, zeroblob(200) FROM c");
  sqlite3_progress_handler(db, 1, progress, 0);
  RC(sqlite3_exec(db, "SELECT sum(x) FROM big", 0, 0, 0));
  INT(calls > 10);
  calls = 0;
  limit = 5;
  TRY(db, sqlite3_exec(db, "SELECT sum(x) FROM big", 0, 0, 0));
  INT(calls);
  sqlite3_progress_handler(db, 0, 0, 0);
  RC(sqlite3_exec(db, "SELECT sum(x) FROM big", 0, 0, 0));
  s = prep(db, "SELECT x FROM big");
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
    if (++n == 100) {
      sqlite3_interrupt(db);
      INT(sqlite3_is_interrupted(db));
    }
  }
  INT(rc);
  INT(n);
  ERR(db);
  RC(sqlite3_finalize(s));
  RC(sqlite3_exec(db, "SELECT 1", 0, 0, 0));
  INT(sqlite3_is_interrupted(db));
}

static void drop_data(void *p) { printf("  dropped %s\n", (char *)p); }

static void client(sqlite3 *db) {
  STR(sqlite3_get_clientdata(db, "k"));
  RC(sqlite3_set_clientdata(db, "k", "v1", drop_data));
  STR(sqlite3_get_clientdata(db, "k"));
  STR(sqlite3_get_clientdata(db, "K"));
  RC(sqlite3_set_clientdata(db, "k", "v2", drop_data));
  RC(sqlite3_set_clientdata(db, "j", "v3", drop_data));
  RC(sqlite3_set_clientdata(db, "j", 0, 0));
  STR(sqlite3_get_clientdata(db, "k"));
}

int main(void) {
  sqlite3 *db = open_db(":memory:");
  sqlite3_stmt *s;
  RC(sqlite3_errcode(db));
  STR(sqlite3_errmsg(db));
  INT(sqlite3_changes(db));
  several(db);
  transactions(db);
  exec(db);
  tracing(db);
  stopping(db);
  client(db);
  s = prep(db, "SELECT a FROM t");
  sqlite3_step(s);
  TRY(db, sqlite3_close(db));
  RC(sqlite3_close_v2(db));
  /* The connection lives on until its last statement goes. */
  walk(s);
  RC(sqlite3_finalize(s));
  RC(sqlite3_close(0));
  RC(sqlite3_close_v2(0));
  RC(sqlite3_errcode(0));
  STR(sqlite3_errmsg(0));
  return 0;
}
