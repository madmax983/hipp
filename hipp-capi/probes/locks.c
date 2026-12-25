/* Two connections on one file: locks, busy handlers, what each sees. */
#include <sys/stat.h>
#include "probe.h"

static int asked, most;
static int ask(void *p, int n) {
  printf("  busy %s %d\n", (const char *)p, n);
  asked++;
  return n < most;
}

/* What a handler lets go of at its second call. */
static sqlite3 *holder;
static int let_go(void *p, int n) {
  (void)p;
  printf("  busy %d\n", n);
  if (n == 1) RC(sqlite3_exec(holder, "COMMIT", 0, 0, 0));
  return n < 5;
}

static void size(const char *name) {
  struct stat st;
  if (stat(name, &st)) printf("  %s is not there\n", name);
  else printf("  %s has %ld bytes\n", name, (long)st.st_size);
}

static void state(const char *who, sqlite3 *db) {
  printf("  %s: autocommit %d, transaction %d, error %d %s\n", who, sqlite3_get_autocommit(db),
         sqlite3_txn_state(db, "main"), sqlite3_errcode(db), sqlite3_errmsg(db));
}

static void rollback_mode(void) {
  sqlite3 *a = open_db("l.db"), *b = open_db("l.db");
  sqlite3_stmt *s, *w;
  sqlite3_int64 n = 7;
  size("l.db");
  sqlite3_free(sqlite3_serialize(a, "main", &n, 0));
  INT(n);
  run(a, "SELECT * FROM sqlite_schema");
  run(b, "BEGIN IMMEDIATE; COMMIT");
  size("l.db");
  run(a, "CREATE TABLE t(a)");
  run(b, "CREATE TABLE u(a)");
  run(a, "INSERT INTO t VALUES(1), (2), (3); INSERT INTO u VALUES(10)");
  run(b, "SELECT * FROM t, u");
  run(b, "INSERT INTO t VALUES(4)");
  run(a, "SELECT count(*) FROM t");

  /* One writes, the other reads and then writes. */
  run(a, "BEGIN; UPDATE t SET a = a + 100");
  state("a", a);
  run(b, "SELECT max(a) FROM t");
  run(b, "INSERT INTO t VALUES(5)");
  state("b", b);
  run(b, "BEGIN IMMEDIATE");
  state("b", b);
  run(a, "COMMIT");
  run(b, "SELECT max(a) FROM t");

  /* A reader part-way keeps a writer from its commit. */
  s = prep(b, "SELECT a FROM t ORDER BY rowid");
  INT(sqlite3_step(s));
  state("b", b);
  run(a, "INSERT INTO t VALUES(6)");
  state("a", a);
  run(a, "BEGIN; INSERT INTO t VALUES(6)");
  run(a, "COMMIT");
  state("a", a);
  RC(sqlite3_reset(s));
  run(a, "COMMIT");
  state("a", a);

  /* The same with a statement of its own for each. */
  w = prep(a, "INSERT INTO t VALUES(7)");
  INT(sqlite3_step(s));
  INT(sqlite3_step(w));
  TRY(a, sqlite3_reset(w));
  INT(sqlite3_step(w));
  while (sqlite3_step(s) == SQLITE_ROW) {}
  INT(sqlite3_step(w));
  RC(sqlite3_finalize(w));
  RC(sqlite3_finalize(s));
  run(b, "SELECT count(*) FROM t");

  /* Exclusive: nobody reads. */
  run(a, "BEGIN EXCLUSIVE");
  run(b, "SELECT count(*) FROM t");
  s = prep(b, "SELECT count(*) FROM t");
  if (s) INT(sqlite3_step(s));
  RC(sqlite3_finalize(s));
  run(b, "BEGIN; SELECT 1");
  run(b, "SELECT count(*) FROM t");
  state("b", b);
  run(b, "COMMIT");
  run(a, "ROLLBACK");

  /* The schema changes under a prepared statement. */
  s = prep(b, "SELECT * FROM u");
  INT(sqlite3_step(s));
  INT(sqlite3_step(s));
  RC(sqlite3_reset(s));
  run(a, "ALTER TABLE u ADD COLUMN b DEFAULT 'new'");
  INT(sqlite3_step(s));
  INT(sqlite3_column_count(s));
  STR(sqlite3_column_text(s, 1));
  RC(sqlite3_finalize(s));
  run(a, "DROP TABLE u");
  run(b, "SELECT * FROM u");
  RC(sqlite3_close(b));
  RC(sqlite3_close(a));
  size("l.db");
  size("l.db-journal");
}

static void handlers(void) {
  sqlite3 *a = open_db("l.db"), *b = open_db("l.db");
  sqlite3_int64 n;
  void *image;
  most = 2;
  /* Set before the file is read. */
  RC(sqlite3_busy_handler(b, ask, (void *)"early"));
  run(a, "BEGIN EXCLUSIVE");
  run(b, "SELECT count(*) FROM t");
  run(b, "INSERT INTO t VALUES(8)");
  run(a, "COMMIT");
  run(b, "SELECT count(*) FROM t");
  run(a, "BEGIN EXCLUSIVE");
  RC(sqlite3_busy_handler(b, ask, (void *)"late"));
  run(b, "BEGIN IMMEDIATE");
  run(b, "PRAGMA busy_timeout");
  RC(sqlite3_busy_timeout(b, 12));
  asked = 0;
  run(b, "PRAGMA busy_timeout");
  run(b, "BEGIN IMMEDIATE");
  INT(asked);
  RC(sqlite3_busy_handler(b, ask, (void *)"again"));
  run(b, "PRAGMA busy_timeout = 5");
  run(b, "SELECT count(*) FROM t");
  RC(sqlite3_busy_timeout(b, -1));
  run(b, "PRAGMA busy_timeout");
  run(b, "SELECT count(*) FROM t");
  RC(sqlite3_busy_handler(b, 0, 0));
  run(b, "SELECT count(*) FROM t");
  image = sqlite3_serialize(b, "main", &n, 0);
  INT(image == 0);
  INT(n);
  sqlite3_free(image);

  /* The lock goes while the handler waits. */
  holder = a;
  run(a, "INSERT INTO t VALUES(9)");
  RC(sqlite3_busy_handler(b, let_go, 0));
  run(b, "INSERT INTO t VALUES(10)");
  run(a, "SELECT count(*) FROM t");
  image = sqlite3_serialize(b, "main", &n, 0);
  INT(image == 0);
  INT(n);
  sqlite3_free(image);

  /* Not asked where waiting could be for ever: both read, both write. */
  RC(sqlite3_busy_handler(b, ask, (void *)"deadlock"));
  run(a, "BEGIN; SELECT count(*) FROM t");
  run(b, "BEGIN; SELECT count(*) FROM t");
  state("b", b);
  run(a, "UPDATE t SET a = 0");
  run(b, "UPDATE t SET a = 1");
  run(b, "COMMIT");
  run(a, "COMMIT");

  /* An attached file. */
  run(b, "ATTACH 'm.db' AS m; CREATE TABLE m.x(a)");
  run(a, "ATTACH 'm.db' AS m; BEGIN IMMEDIATE");
  run(b, "INSERT INTO m.x VALUES(1)");
  run(a, "COMMIT");
  run(b, "INSERT INTO m.x VALUES(1)");
  run(a, "SELECT * FROM m.x");
  RC(sqlite3_close(a));
  RC(sqlite3_close(b));
}

static void log_mode(void) {
  sqlite3 *a = open_db("w.db"), *b = open_db("w.db"), *c;
  sqlite3_stmt *s;
  int log = 5, done = 5;
  run(a, "PRAGMA journal_mode = wal; CREATE TABLE t(a); INSERT INTO t VALUES(1), (2)");
  size("w.db-shm");
  s = prep(b, "SELECT a FROM t");
  INT(sqlite3_step(s));
  run(a, "INSERT INTO t VALUES(3)");
  INT(sqlite3_step(s));
  INT(sqlite3_step(s));
  RC(sqlite3_finalize(s));
  run(b, "SELECT count(*) FROM t");

  /* An old snapshot cannot write. */
  most = 1;
  RC(sqlite3_busy_handler(b, ask, (void *)"wal"));
  run(b, "BEGIN; SELECT count(*) FROM t");
  run(a, "INSERT INTO t VALUES(4)");
  run(b, "SELECT count(*) FROM t");
  run(b, "INSERT INTO t VALUES(5)");
  state("b", b);
  run(b, "COMMIT");
  run(a, "BEGIN IMMEDIATE");
  run(b, "INSERT INTO t VALUES(5)");
  TRY(b, sqlite3_wal_checkpoint_v2(b, 0, SQLITE_CHECKPOINT_TRUNCATE, &log, &done));
  printf("  %d %d\n", log, done);
  run(a, "COMMIT");
  RC(sqlite3_wal_checkpoint_v2(b, 0, SQLITE_CHECKPOINT_TRUNCATE, &log, &done));
  printf("  %d %d\n", log, done);
  size("w.db-wal");

  RC(sqlite3_open_v2("w.db", &c, SQLITE_OPEN_READONLY, 0));
  run(c, "SELECT count(*) FROM t");
  run(c, "BEGIN IMMEDIATE");
  run(c, "COMMIT");
  run(b, "INSERT INTO t VALUES(6)");
  run(c, "SELECT count(*) FROM t");
  run(a, "PRAGMA journal_mode = delete");
  RC(sqlite3_close(a));
  size("w.db-wal");
  RC(sqlite3_close(c));
  run(b, "PRAGMA journal_mode = delete");
  RC(sqlite3_close(b));
  size("w.db-wal");
  size("w.db-shm");
}

int main(void) {
  rollback_mode();
  handlers();
  log_mode();
  return 0;
}
