/* What the probe programs share. Each is compiled twice, against SQLite
** 3.54.1 and against hipp, and has to print the same (`cargo xtask capi`).
** A probe runs in an empty directory of its own. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "sqlite3.h"

/* Prints a call's result code, and the connection's error state. */
#define RC(e) printf("%d: %s => %d\n", __LINE__, #e, (int)(e))
#define INT(e) printf("%d: %s = %lld\n", __LINE__, #e, (long long)(e))
#define STR(e) printf("%d: %s = %s\n", __LINE__, #e, show((const char *)(e)))
#define ERR(db)                                                             \
  printf("%d: errcode %d/%d offset %d: %s\n", __LINE__, sqlite3_errcode(db), \
         sqlite3_extended_errcode(db), sqlite3_error_offset(db),             \
         sqlite3_errmsg(db))
/* A call that is expected to go either way, with its message. */
#define TRY(db, e)     \
  do {                 \
    RC(e);             \
    ERR(db);           \
  } while (0)

static const char *show(const char *z) { return z ? z : "(null)"; }

static sqlite3 *open_db(const char *name) {
  sqlite3 *db = 0;
  int rc = sqlite3_open(name, &db);
  if (rc) printf("open %s: %d %s\n", name, rc, sqlite3_errmsg(db));
  return db;
}

static int print_row(void *arg, int n, char **v, char **names) {
  int i;
  (void)arg;
  for (i = 0; i < n; i++) printf("%s%s=%s", i ? "|" : "  ", names[i], show(v[i]));
  printf("\n");
  return 0;
}

/* Runs SQL and prints its rows, then its result. */
static int run(sqlite3 *db, const char *sql) {
  char *err = 0;
  int rc = sqlite3_exec(db, sql, print_row, 0, &err);
  printf("exec [%s] => %d %s\n", sql, rc, show(err));
  sqlite3_free(err);
  return rc;
}

static sqlite3_stmt *prep(sqlite3 *db, const char *sql) {
  sqlite3_stmt *s = 0;
  int rc = sqlite3_prepare_v2(db, sql, -1, &s, 0);
  if (rc) printf("prepare [%s]: %d %s\n", sql, rc, sqlite3_errmsg(db));
  return s;
}

/* Prints a column by each of the accessors that keep its type. */
static void cell(sqlite3_stmt *s, int i) {
  static const char *const type[] = {"?", "int", "real", "text", "blob", "null"};
  int t = sqlite3_column_type(s, i);
  const unsigned char *b;
  int k, n;
  printf("  %d %s ", i, type[t]);
  switch (t) {
    case SQLITE_INTEGER:
      printf("%lld", (long long)sqlite3_column_int64(s, i));
      break;
    case SQLITE_FLOAT:
      printf("%.17g", sqlite3_column_double(s, i));
      break;
    default:
      b = sqlite3_column_blob(s, i);
      n = sqlite3_column_bytes(s, i);
      printf("%d:", n);
      for (k = 0; k < n; k++) printf("%02x", b[k]);
      break;
  }
  printf("\n");
}

/* Steps a statement to its end, printing the rows. */
static int walk(sqlite3_stmt *s) {
  int rc, i;
  while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
    for (i = 0; i < sqlite3_column_count(s); i++) cell(s, i);
  }
  printf("  end %d\n", rc);
  return rc;
}
