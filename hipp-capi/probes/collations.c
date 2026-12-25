/* Application-defined collations. */
#include "probe.h"

static int ngone, which;
static void gone(void *p) {
  const char *z = p;
  ngone++;
  while (*z) which += *z++;
}
#define CREATE(e)                                    \
  do {                                               \
    RC(e);                                           \
    printf("  destroyed %d (%d)\n", ngone, which);   \
  } while (0)

/* Backwards; the data, if any, is a flag set at each call. */
static int back(void *p, int na, const void *a, int nb, const void *b) {
  int c = memcmp(a, b, na < nb ? na : nb);
  (void)p;
  return -100 * (c ? c : na - nb);
}
static int length(void *p, int na, const void *a, int nb, const void *b) {
  (void)p;
  (void)a;
  (void)b;
  return na - nb;
}
/* Shows the bytes it is given. */
static int shown;
static int show_bytes(void *p, int na, const void *a, int nb, const void *b) {
  int i;
  if (!shown++) {
    printf("  %s", (const char *)p);
    for (i = 0; i < na; i++) printf(" %02x", ((const unsigned char *)a)[i]);
    printf(" /");
    for (i = 0; i < nb; i++) printf(" %02x", ((const unsigned char *)b)[i]);
    printf("\n");
  }
  return 0;
}

static void need(void *p, sqlite3 *db, int enc, const char *name) {
  printf("  needs %s (%d, %s)\n", name, enc, (const char *)p);
  if (name[0] == 'n') sqlite3_create_collation(db, name, enc, 0, back);
}
static void need16(void *p, sqlite3 *db, int enc, const void *name) {
  const char *z = name;
  (void)p;
  printf("  needs16 %c%c (%d)\n", z[0], z[2], enc);
  sqlite3_create_collation16(db, name, SQLITE_UTF8, 0, back);
}

int main(void) {
  sqlite3 *db = open_db("c.db");
  sqlite3_stmt *s;
  static const char wide[] = "w\0i\0d\0e\0\0";

  run(db, "CREATE TABLE p(x)");
  CREATE(sqlite3_create_collation_v2(db, "back", SQLITE_UTF8, "first", back, gone));
  CREATE(sqlite3_create_collation(db, "len", SQLITE_UTF8, 0, length));
  run(db, "CREATE TABLE t(a TEXT COLLATE back, b TEXT)");
  run(db, "INSERT INTO t VALUES('a','ccc'),('b','a'),('c','bb'),('B','aa')");
  run(db, "SELECT a FROM t ORDER BY a");
  run(db, "SELECT b FROM t ORDER BY b COLLATE len, b");
  run(db, "SELECT a FROM t WHERE a < 'b'");
  run(db, "SELECT max(a), min(a) FROM t");
  run(db, "SELECT count(*) FROM t GROUP BY b COLLATE LEN");
  run(db, "SELECT 'ab' = 'xy' COLLATE len, 'ab' IN ('a', 'xy' COLLATE len)");
  run(db, "CREATE INDEX ta ON t(a); CREATE UNIQUE INDEX tb ON t(b COLLATE len)");
  run(db, "CREATE INDEX tb ON t(b COLLATE len, b)");
  run(db, "SELECT a FROM t WHERE a >= 'b' ORDER BY a");
  run(db, "PRAGMA integrity_check");
  run(db, "SELECT 1 ORDER BY 1 COLLATE nope");
  ERR(db);

  /* Replacing and removing. */
  s = prep(db, "SELECT 'a' < 'b' COLLATE back");
  walk(s);
  sqlite3_reset(s);
  CREATE(sqlite3_create_collation_v2(db, "BACK", SQLITE_UTF8, "second", length, gone));
  walk(s);
  TRY(db, sqlite3_reset(s));
  CREATE(sqlite3_create_collation_v2(db, "back", SQLITE_UTF8, "third", back, gone));
  walk(s);
  sqlite3_finalize(s);
  s = prep(db, "SELECT x FROM (SELECT 1 AS x UNION ALL SELECT 2)");
  sqlite3_step(s);
  TRY(db, sqlite3_create_collation_v2(db, "back", SQLITE_UTF8, "late", back, gone));
  TRY(db, sqlite3_create_collation_v2(db, "other", SQLITE_UTF8, "other", back, gone));
  TRY(db, sqlite3_create_collation_v2(db, "nocase", SQLITE_UTF8, "nc", back, gone));
  sqlite3_finalize(s);
  CREATE(sqlite3_create_collation(db, "len", SQLITE_UTF8, 0, 0));
  run(db, "SELECT 'a' = 'b' COLLATE len");
  CREATE(sqlite3_create_collation(db, "never", SQLITE_UTF8, 0, 0));
  CREATE(sqlite3_create_collation(db, "nocase", SQLITE_UTF8, 0, length));
  run(db, "SELECT 'a' = 'b' COLLATE nocase");

  /* Misuse: the destructor does not run. */
  CREATE(sqlite3_create_collation_v2(db, "bad", 5, "enc", back, gone));
  CREATE(sqlite3_create_collation_v2(db, "bad", 0, "enc", back, gone));

  /* Encodings: UTF-8 is preferred, whichever came last. */
  CREATE(sqlite3_create_collation_v2(db, "enc", SQLITE_UTF16LE, "le", show_bytes, gone));
  run(db, "SELECT 'h\xc3\xa9' = 'a' COLLATE enc");
  CREATE(sqlite3_create_collation_v2(db, "enc16", SQLITE_UTF16BE, "be", show_bytes, gone));
  shown = 0;
  run(db, "SELECT 'h\xc3\xa9' = 'a' COLLATE enc16");
  CREATE(sqlite3_create_collation_v2(db, "enc", SQLITE_UTF8, "utf8", show_bytes, gone));
  shown = 0;
  run(db, "SELECT 'h\xc3\xa9' = 'a' COLLATE enc");
  CREATE(sqlite3_create_collation16(db, wide, SQLITE_UTF16, "native", show_bytes));
  shown = 0;
  run(db, "SELECT 'x' = 'y' COLLATE wide");
  RC(sqlite3_close(db));
  printf("  destroyed %d (%d)\n", ngone, which);

  /* A collation asked for when it is needed. */
  db = open_db("c.db");
  run(db, "SELECT x FROM p");
  RC(sqlite3_collation_needed(db, (void *)"arg", need));
  run(db, "SELECT 'a' < 'b' COLLATE nice");
  run(db, "SELECT 'a' < 'b' COLLATE \"nice\"");
  run(db, "SELECT 'a' < 'b' COLLATE unknown");
  RC(sqlite3_collation_needed16(db, 0, need16));
  run(db, "SELECT 'a' < 'b' COLLATE fresh");
  /* One that only a table names. */
  run(db, "CREATE TABLE u(a COLLATE only UNIQUE)");
  RC(sqlite3_close(db));
  db = open_db("c.db");
  sqlite3_create_collation(db, "back", SQLITE_UTF8, 0, back);
  sqlite3_create_collation(db, "len", SQLITE_UTF8, 0, length);
  RC(sqlite3_collation_needed16(db, 0, need16));
  run(db, "INSERT INTO u VALUES('a'), ('b')");
  run(db, "SELECT a FROM u ORDER BY a");
  s = 0;
  RC(sqlite3_prepare16_v2(db, "S\0E\0L\0E\0C\0T\0 \0" "1\0;\0 \0\0", -1, &s, 0));
  walk(s);
  sqlite3_finalize(s);
  RC(sqlite3_collation_needed(db, 0, 0));
  run(db, "SELECT 'a' < 'b' COLLATE gone");
  RC(sqlite3_close(db));
  return 0;
}
