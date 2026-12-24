/* Application-defined functions: scalar, aggregate and window. */
#include "probe.h"

/* How many destructors and xFinal calls ran, and a sum that tells which.
** (SQLite does not promise when they run, so they do not print.) */
static int ngone, which, nfinal;
static void gone(void *p) {
  const char *z = p;
  ngone++;
  while (*z) which += *z++;
}
#define CREATE(e) \
  do {            \
    RC(e);        \
    calls();      \
  } while (0)
static void calls(void) {
  printf("  destroyed %d (%d), finished %d\n", ngone, which, nfinal);
}

/* Shows each argument by every accessor, and returns their number. */
static void args(sqlite3_context *c, int n, sqlite3_value **v) {
  int i;
  for (i = 0; i < n; i++) {
    int t = sqlite3_value_type(v[i]);
    printf("  arg %d type %d", i, t);
    printf(" int %lld real %g", (long long)sqlite3_value_int64(v[i]),
           sqlite3_value_double(v[i]));
    printf(" text %s", show((const char *)sqlite3_value_text(v[i])));
    printf(" bytes %d subtype %u", sqlite3_value_bytes(v[i]),
           sqlite3_value_subtype(v[i]));
    printf(" bytes16 %d\n", sqlite3_value_bytes16(v[i]));
  }
  sqlite3_result_int(c, n);
}

/* pick(kind, x): each way to return a result. */
static void pick(sqlite3_context *c, int n, sqlite3_value **v) {
  static const char text[] = "ab\0cd";
  static const unsigned char wide[] = {'h', 0, 0xe9, 0, 0, 0};
  static const unsigned char big[] = {0, 'h', 0, 0xe9, 0, 0};
  sqlite3_str *s;
  (void)n;
  switch (sqlite3_value_int(v[0])) {
    case 0: break;
    case 1: sqlite3_result_int(c, -7); break;
    case 2: sqlite3_result_int64(c, 1LL << 40); break;
    case 3: sqlite3_result_double(c, 2.5); break;
    case 4: sqlite3_result_double(c, 0.0 / 0.0); break;
    case 5: sqlite3_result_text(c, text, -1, SQLITE_STATIC); break;
    case 6: sqlite3_result_text(c, text, 5, SQLITE_TRANSIENT); break;
    case 7: sqlite3_result_text(c, 0, 3, gone); break;
    case 8: sqlite3_result_blob(c, text, 5, SQLITE_STATIC); break;
    case 9: sqlite3_result_blob64(c, text, 0, SQLITE_STATIC); break;
    case 10: sqlite3_result_text16le(c, wide, -1, SQLITE_STATIC); break;
    case 11: sqlite3_result_text16be(c, big, 4, SQLITE_STATIC); break;
    case 12: sqlite3_result_text64(c, text, 2, SQLITE_STATIC, SQLITE_UTF8); break;
    case 13: sqlite3_result_text64(c, (const char *)wide, 4, SQLITE_STATIC, SQLITE_UTF16LE); break;
    case 14: sqlite3_result_zeroblob(c, 4); break;
    case 15: sqlite3_result_zeroblob(c, -4); break;
    case 16: INT(sqlite3_result_zeroblob64(c, 1ULL << 40)); break;
    case 17: sqlite3_result_value(c, v[1]); break;
    case 18: sqlite3_result_text(c, "owned", -1, gone); break;
    case 19: sqlite3_result_text(c, sqlite3_mprintf("%d%%", 9), -1, sqlite3_free); break;
    case 20: sqlite3_result_error(c, "a message, cut", 9); break;
    case 21: sqlite3_result_error(c, "whole", -1); break;
    case 22: sqlite3_result_error_code(c, SQLITE_CONSTRAINT); break;
    case 23: sqlite3_result_error(c, "kept", -1); sqlite3_result_error_code(c, SQLITE_IOERR_READ); break;
    case 24: sqlite3_result_error_code(c, SQLITE_FULL); sqlite3_result_error(c, "later", -1); break;
    case 25: sqlite3_result_error_toobig(c); break;
    case 26: sqlite3_result_error_nomem(c); break;
    case 27: sqlite3_result_error_code(c, 0); break;
    case 28: sqlite3_result_error(c, "first", -1); sqlite3_result_int(c, 12); break;
    case 29: sqlite3_result_int(c, 1); sqlite3_result_error_code(c, SQLITE_ABORT); break;
    case 30: sqlite3_result_error(c, "x", -1); sqlite3_result_null(c); break;
    case 31: sqlite3_result_int(c, 3); sqlite3_result_null(c); break;
    case 32: sqlite3_result_error16(c, wide, -1); break;
    case 33: sqlite3_result_text(c, "[1,2]", -1, SQLITE_STATIC); sqlite3_result_subtype(c, 'J'); break;
    case 34: sqlite3_result_subtype(c, 'J'); sqlite3_result_text(c, "[1,2]", -1, SQLITE_STATIC); break;
    case 35:
    case 36:
    case 37:
      s = sqlite3_str_new(sqlite3_context_db_handle(c));
      if (sqlite3_value_int(v[0]) != 37) sqlite3_str_appendf(s, "n=%d", 5);
      sqlite3_result_str(c, s, sqlite3_value_int(v[0]) == 35 ? SQLITE_COPY : SQLITE_XFER);
      INT(sqlite3_str_length(s));
      sqlite3_str_free(s);
      break;
    case 38:
      s = sqlite3_str_new(0);
      sqlite3_str_appendall(s, "finished");
      sqlite3_result_str(c, s, SQLITE_FINISH);
      break;
    case 39: sqlite3_result_error_code(c, SQLITE_CONSTRAINT_UNIQUE); break;
    case 40: sqlite3_result_pointer(c, (void *)"pointer", "kind", gone); break;
  }
}

static void user(sqlite3_context *c, int n, sqlite3_value **v) {
  const char *z = sqlite3_user_data(c);
  (void)v;
  sqlite3_result_text(c, sqlite3_mprintf("%s/%d", show(z), n), -1, sqlite3_free);
}

/* What a function may read of its connection. */
static void about(sqlite3_context *c, int n, sqlite3_value **v) {
  sqlite3 *db = sqlite3_context_db_handle(c);
  (void)n;
  (void)v;
  sqlite3_result_text(
      c,
      sqlite3_mprintf("%lld %d %d %d %d %s", sqlite3_last_insert_rowid(db),
                      sqlite3_changes(db), sqlite3_total_changes(db),
                      sqlite3_get_autocommit(db),
                      sqlite3_limit(db, SQLITE_LIMIT_LENGTH, -1),
                      show(sqlite3_get_clientdata(db, "mine"))),
      -1, sqlite3_free);
}

/* aux(): what is kept for an argument during a call. */
static void aux(sqlite3_context *c, int n, sqlite3_value **v) {
  (void)n;
  (void)v;
  sqlite3_set_auxdata(c, 0, (void *)"one", 0);
  sqlite3_set_auxdata(c, 1, (void *)"two", gone);
  printf("  aux %s", show(sqlite3_get_auxdata(c, 0)));
  printf(" %s", show(sqlite3_get_auxdata(c, 1)));
  printf(" %s\n", show(sqlite3_get_auxdata(c, 2)));
  sqlite3_set_auxdata(c, 1, (void *)"three", gone);
  printf("  aux %s\n", show(sqlite3_get_auxdata(c, 1)));
}

/* cat(x): joins texts; its state owns memory. */
struct cat {
  char *z;
  int n;
};
static void cat_step(sqlite3_context *c, int n, sqlite3_value **v) {
  struct cat *p = sqlite3_aggregate_context(c, sizeof *p);
  char *z;
  (void)n;
  if (sqlite3_value_type(v[0]) == SQLITE_NULL) {
    sqlite3_result_error(c, "cat() of NULL", -1);
    return;
  }
  z = sqlite3_mprintf("%s%s", p->z ? p->z : "", sqlite3_value_text(v[0]));
  sqlite3_free(p->z);
  p->z = z;
  p->n++;
}
static void cat_inverse(sqlite3_context *c, int n, sqlite3_value **v) {
  struct cat *p = sqlite3_aggregate_context(c, sizeof *p);
  int k = sqlite3_value_bytes(v[0]);
  (void)n;
  memmove(p->z, p->z + k, strlen(p->z + k) + 1);
  p->n--;
}
static void cat_value(sqlite3_context *c) {
  struct cat *p = sqlite3_aggregate_context(c, 0);
  if (p) sqlite3_result_text(c, sqlite3_mprintf("%s:%d", p->z, p->n), -1, sqlite3_free);
}
static void cat_final(sqlite3_context *c) {
  struct cat *p = sqlite3_aggregate_context(c, 0);
  nfinal++;
  cat_value(c);
  if (p) sqlite3_free(p->z);
}

static void count_step(sqlite3_context *c, int n, sqlite3_value **v) {
  (void)n;
  (void)v;
  sqlite3_aggregate_context(c, 8);
}
static void count_final(sqlite3_context *c) {
  int *p = sqlite3_aggregate_context(c, 8);
  sqlite3_result_int(c, p[0] * 100 + sqlite3_aggregate_count(c));
}
static void bad_final(sqlite3_context *c) {
  sqlite3_result_error(c, "no result", -1);
}

int main(void) {
  sqlite3 *db = open_db(":memory:");
  sqlite3_stmt *s;
  char long_name[300];
  int i;

  /* Values in and out. */
  RC(sqlite3_create_function(db, "args", -1, SQLITE_UTF8, 0, args, 0, 0));
  run(db, "SELECT args()");
  run(db, "SELECT args(1, -2.5, '12abc', x'4142', NULL, 'h\xc3\xa9')");
  run(db, "SELECT args(json('[1]'), 1e300, 9223372036854775807)");
  RC(sqlite3_create_function(db, "pick", -1, SQLITE_UTF8, 0, pick, 0, 0));
  for (i = 0; i <= 40; i++) {
    char z[80];
    printf("-- pick %d\n", i);
    sprintf(z, "SELECT pick(%d, 'same')", i);
    s = prep(db, z);
    sqlite3_extended_result_codes(db, i % 2);
    walk(s);
    ERR(db);
    RC(sqlite3_finalize(s));
    calls();
  }
  sqlite3_extended_result_codes(db, 0);
  run(db, "SELECT typeof(pick(5)), length(pick(6)), quote(pick(8)), quote(pick(14))");
  run(db, "SELECT json_array(pick(33)), json_array(pick(34)), json_array(pick(17, json('[3]')))");
  run(db, "SELECT args(pick(33)), args(pick(33) || '')");

  /* Lookup by argument count, names, replacing and removing. */
  CREATE(sqlite3_create_function_v2(db, "who", 1, SQLITE_UTF8, "one", user, 0, 0, gone));
  CREATE(sqlite3_create_function_v2(db, "WHO", -1, SQLITE_UTF8, "any", user, 0, 0, gone));
  CREATE(sqlite3_create_function_v2(db, "who", 0, SQLITE_UTF16, 0, user, 0, 0, 0));
  run(db, "SELECT who(), who(1), Who(1, 2)");
  s = prep(db, "SELECT who(5)");
  CREATE(sqlite3_create_function_v2(db, "who", 1, SQLITE_UTF8, "uno", user, 0, 0, gone));
  walk(s);
  sqlite3_reset(s);
  CREATE(sqlite3_create_function_v2(db, "who", 1, SQLITE_UTF8, 0, 0, 0, 0, 0));
  walk(s);
  sqlite3_finalize(s);
  CREATE(sqlite3_create_function_v2(db, "who", 7, SQLITE_UTF8, 0, 0, 0, 0, 0));
  CREATE(sqlite3_create_function_v2(db, "nobody", 1, SQLITE_UTF8, "none", 0, 0, 0, gone));
  run(db, "SELECT nobody(1)");
  RC(sqlite3_create_function(db, "abs", 1, SQLITE_UTF8, "mine", user, 0, 0));
  run(db, "SELECT abs(-1)");
  RC(sqlite3_create_function(db, "abs", 1, SQLITE_UTF8, 0, 0, 0, 0));
  run(db, "SELECT abs(-1)");
  RC(sqlite3_create_function(db, "abs", 1, SQLITE_UTF8, "again", user, 0, 0));
  run(db, "SELECT abs(-1)");
  {
    static const char wide[] = "w\0i\0d\0e\0\0";
    RC(sqlite3_create_function16(db, wide, 0, SQLITE_UTF16, "w", user, 0, 0));
    run(db, "SELECT wide()");
  }

  /* A running statement keeps its functions. */
  run(db, "CREATE TABLE t(a, b); INSERT INTO t VALUES(1,'x'),(2,'y'),(3,'z'),(4,'x')");
  s = prep(db, "SELECT a FROM t");
  sqlite3_step(s);
  TRY(db, sqlite3_create_function_v2(db, "who", -1, SQLITE_UTF8, "late", user, 0, 0, gone));
  TRY(db, sqlite3_create_function_v2(db, "who", -1, SQLITE_UTF8, 0, 0, 0, 0, 0));
  TRY(db, sqlite3_create_function_v2(db, "fresh", 0, SQLITE_UTF8, "new", user, 0, 0, gone));
  run(db, "SELECT fresh()");
  sqlite3_finalize(s);

  /* Misuse. */
  CREATE(sqlite3_create_function_v2(db, "m", 1, SQLITE_UTF8, "both", user, cat_step, cat_final, gone));
  CREATE(sqlite3_create_function_v2(db, "m", 1, SQLITE_UTF8, "no final", 0, cat_step, 0, gone));
  CREATE(sqlite3_create_function_v2(db, "m", 1001, SQLITE_UTF8, "many", user, 0, 0, gone));
  CREATE(sqlite3_create_function_v2(db, "m", -2, SQLITE_UTF8, "few", user, 0, 0, gone));
  CREATE(sqlite3_create_function_v2(db, 0, 1, SQLITE_UTF8, "no name", user, 0, 0, gone));
  CREATE(sqlite3_create_window_function(db, "m", 1, SQLITE_UTF8, "no inverse", cat_step, cat_final, cat_value, 0, gone));
  memset(long_name, 'n', sizeof long_name);
  long_name[256] = 0;
  RC(sqlite3_create_function(db, long_name, 1, SQLITE_UTF8, 0, user, 0, 0));
  long_name[255] = 0;
  RC(sqlite3_create_function(db, long_name, 1, SQLITE_UTF8, 0, user, 0, 0));
  ERR(db);

  /* Flags. */
  RC(sqlite3_create_function(db, "det", 1, SQLITE_UTF8 | SQLITE_DETERMINISTIC, "d", user, 0, 0));
  RC(sqlite3_create_function(db, "direct", 1, SQLITE_UTF8 | SQLITE_DIRECTONLY, "o", user, 0, 0));
  run(db, "CREATE INDEX i1 ON t(who(a))");
  run(db, "CREATE INDEX i2 ON t(det(a))");
  run(db, "CREATE VIEW v AS SELECT direct(a) FROM t; SELECT * FROM v");
  run(db, "SELECT direct(1)");
  run(db, "SELECT a FROM t WHERE det(a) = 'd/1' ORDER BY a");
  RC(sqlite3_create_function(db, "safe", 1, SQLITE_UTF8 | SQLITE_INNOCUOUS, "s", user, 0, 0));
  run(db, "CREATE VIEW vs AS SELECT safe(a) FROM t; CREATE VIEW vw AS SELECT who(a) FROM t");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0, 0));
  run(db, "SELECT * FROM vs");
  run(db, "SELECT * FROM vw");
  run(db, "SELECT who(1)");
  RC(sqlite3_db_config(db, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 1, 0));
  run(db, "DROP VIEW vs; DROP VIEW vw");

  /* Reading the connection. */
  RC(sqlite3_set_clientdata(db, "mine", (void *)"client data", 0));
  RC(sqlite3_create_function(db, "about", 0, SQLITE_UTF8, 0, about, 0, 0));
  run(db, "SELECT about()");
  run(db, "UPDATE t SET b = b WHERE a < 3; BEGIN; SELECT about(); COMMIT");
  RC(sqlite3_create_function(db, "aux", 0, SQLITE_UTF8, 0, aux, 0, 0));
  run(db, "SELECT aux()");

  /* Aggregates. */
  RC(sqlite3_create_function(db, "cat", 1, SQLITE_UTF8, 0, 0, cat_step, cat_final));
  run(db, "SELECT cat(b) FROM t");
  calls();
  run(db, "SELECT cat(b) FROM t WHERE a > 9");
  calls();
  run(db, "SELECT b, cat(a) FROM t GROUP BY b");
  calls();
  run(db, "SELECT cat(DISTINCT b), cat(a) FILTER (WHERE a > 2) FROM t");
  calls();
  run(db, "SELECT cat(a ORDER BY a DESC) FROM t");
  calls();
  run(db, "SELECT cat(CASE WHEN a < 3 THEN a END) FROM t");
  calls();
  ERR(db);
  run(db, "SELECT cat(b) OVER () FROM t");
  calls();
  RC(sqlite3_create_function(db, "steps", 0, SQLITE_UTF8, 0, 0, count_step, count_final));
  run(db, "SELECT steps() FROM t");
  calls();
  run(db, "SELECT steps() FROM t WHERE 0");
  calls();
  RC(sqlite3_create_function(db, "nofinal", 0, SQLITE_UTF8, 0, 0, count_step, bad_final));
  run(db, "SELECT nofinal() FROM t");
  calls();

  /* Window functions. */
  CREATE(sqlite3_create_window_function(db, "wcat", 1, SQLITE_UTF8, "window data", cat_step, cat_final, cat_value, cat_inverse, gone));
  run(db, "SELECT a, wcat(b) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t");
  calls();
  run(db, "SELECT a, wcat(a) OVER (PARTITION BY b ORDER BY a) FROM t");
  calls();
  run(db, "SELECT wcat(b) FROM t");
  calls();

  /* A window's xFinal only cleans up: its failure does not count. */
  RC(sqlite3_create_window_function(db, "wbad", 0, SQLITE_UTF8, 0, count_step, bad_final, count_final, count_step, 0));
  run(db, "SELECT wbad() OVER (ORDER BY a) FROM t");
  run(db, "SELECT wbad() OVER (ORDER BY a EXCLUDE TIES) FROM t");
  run(db, "SELECT wbad() FROM t");

  /* Stand-ins. */
  RC(sqlite3_overload_function(db, "missing", 2));
  run(db, "SELECT missing(1, 2)");
  RC(sqlite3_overload_function(db, "upper", 1));
  run(db, "SELECT upper('up')");
  RC(sqlite3_overload_function(db, "who", 3));
  run(db, "SELECT who(1, 2, 3)");

  /* Operators. */
  RC(sqlite3_create_function(db, "regexp", 2, SQLITE_UTF8, "re", user, 0, 0));
  run(db, "SELECT 'a' REGEXP 'b'");
  RC(sqlite3_close(db));
  calls();
  return 0;
}
