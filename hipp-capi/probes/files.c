/* Opening files: modes, URIs, names, images in memory, checkpoints. */
#include <sys/stat.h>
#include <unistd.h>
#include "probe.h"

static const char *base(const char *z) {
  const char *s;
  if (!z) return "(null)";
  s = strrchr(z, '/');
  return s ? s + 1 : z;
}

static void try_open(const char *name, int flags, const char *vfs) {
  sqlite3 *db = 0;
  const char *f;
  int i;
  int rc = sqlite3_open_v2(name, &db, flags, vfs);
  printf("open_v2 [%s] %x %s => %d %s\n", show(name), flags, show(vfs), rc, sqlite3_errmsg(db));
  if (rc == 0) {
    run(db, "SELECT count(*) FROM sqlite_master");
    f = sqlite3_db_filename(db, "main");
    printf("  file [%s] ro %d", base(f), sqlite3_db_readonly(db, "main"));
    printf(" journal [%s] wal [%s]", base(sqlite3_filename_journal(f)), base(sqlite3_filename_wal(f)));
    printf(" mode %s cache %d n %lld\n", show(sqlite3_uri_parameter(f, "mode")),
           sqlite3_uri_boolean(f, "flag", 7), (long long)sqlite3_uri_int64(f, "n", -3));
    for (i = 0; sqlite3_uri_key(f, i); i++) printf("  key %s\n", sqlite3_uri_key(f, i));
  }
  printf("  close %d\n", sqlite3_close(db));
}

static void opening(void) {
  const int rw = SQLITE_OPEN_READWRITE, ro = SQLITE_OPEN_READONLY, cr = rw | SQLITE_OPEN_CREATE,
            uri = SQLITE_OPEN_URI;
  sqlite3 *db = open_db("a.db");
  INT(access("a.db", F_OK));
  run(db, "CREATE TABLE t(a); INSERT INTO t VALUES(1)");
  RC(sqlite3_close(db));
  try_open("a.db", ro, 0);
  try_open("a.db", rw, 0);
  try_open("a.db", cr, "unix");
  try_open("a.db", cr, "nosuch");
  try_open("a.db", 0, 0);
  try_open("missing.db", ro, 0);
  try_open("missing.db", rw, 0);
  INT(access("missing.db", F_OK));
  try_open("nodir/x.db", cr, 0);
  try_open(".", cr, 0);
  try_open(":memory:", cr, 0);
  try_open("", cr, 0);
  try_open(0, cr, 0);
  try_open("file:a.db", cr | uri, 0);
  try_open("file:a.db?mode=ro&flag=yes&n=42", cr | uri, 0);
  try_open("file:a.db?mode=rwc", ro | uri, 0);
  try_open("file:a.db?mode=bad", cr | uri, 0);
  try_open("file:a.db?cache=bad", cr | uri, 0);
  try_open("file:a.db?vfs=bad", cr | uri, 0);
  try_open("file:%61.db?flag=off&n=x#frag", cr | uri, 0);
  try_open("file://localhost/nodir/a.db", cr | uri, 0);
  try_open("file://host/a.db", cr | uri, 0);
  try_open("file:mem?mode=memory", cr | uri, 0);
  try_open("file::memory:", cr | uri, 0);
  try_open("a.db", cr | SQLITE_OPEN_EXRESCODE, 0);
  try_open("link.db", cr | SQLITE_OPEN_NOFOLLOW, 0);
  if (symlink("a.db", "link.db") == 0) {
    try_open("link.db", cr, 0);
    try_open("link.db", cr | SQLITE_OPEN_NOFOLLOW, 0);
  }
}

static void read_only(void) {
  sqlite3 *db = 0;
  sqlite3_stmt *s;
  sqlite3_open_v2("a.db", &db, SQLITE_OPEN_READONLY, 0);
  TRY(db, sqlite3_exec(db, "INSERT INTO t VALUES(2)", 0, 0, 0));
  TRY(db, sqlite3_exec(db, "CREATE TABLE q(a)", 0, 0, 0));
  TRY(db, sqlite3_exec(db, "CREATE TEMP TABLE q(a); INSERT INTO q VALUES(5)", 0, 0, 0));
  s = prep(db, "UPDATE t SET a=9");
  TRY(db, sqlite3_step(s));
  TRY(db, sqlite3_finalize(s));
  run(db, "SELECT * FROM t, q");
  RC(sqlite3_close(db));
}

static void not_a_database(void) {
  FILE *f = fopen("text.db", "wb");
  sqlite3 *db;
  int i;
  for (i = 0; i < 200; i++) fputs("this is not a database\n", f);
  fclose(f);
  RC(sqlite3_open("text.db", &db));
  TRY(db, sqlite3_exec(db, "SELECT * FROM sqlite_master", 0, 0, 0));
  TRY(db, sqlite3_exec(db, "CREATE TABLE t(a)", 0, 0, 0));
  RC(sqlite3_close(db));
}

static void attached(void) {
  sqlite3 *db = open_db("a.db");
  int i;
  run(db, "ATTACH 'b.db' AS b; CREATE TABLE b.u(x); INSERT INTO b.u VALUES(3)");
  run(db, "ATTACH ':memory:' AS m");
  for (i = -1; i < 5; i++) STR(sqlite3_db_name(db, i));
  STR(base(sqlite3_db_filename(db, "b")));
  STR(base(sqlite3_db_filename(db, "m")));
  STR(base(sqlite3_db_filename(db, "temp")));
  STR(base(sqlite3_db_filename(db, 0)));
  STR(base(sqlite3_db_filename(db, "zz")));
  INT(sqlite3_db_readonly(db, "b"));
  run(db, "SELECT * FROM t, b.u");
  RC(sqlite3_close(db));
}

static void images(void) {
  sqlite3 *db = open_db("a.db"), *to = open_db(":memory:");
  sqlite3_int64 n = -7;
  unsigned char *p = sqlite3_serialize(db, "main", &n, 0);
  FILE *f;
  int same = 1, i, c;
  INT(p != 0);
  INT(n);
  RC(sqlite3_close(db));
  f = fopen("a.db", "rb");
  for (i = 0; (c = fgetc(f)) != EOF; i++) same = same && i < n && p[i] == c;
  fclose(f);
  INT(same && i == n);
  RC(sqlite3_deserialize(to, "main", p, n, n, SQLITE_DESERIALIZE_FREEONCLOSE | SQLITE_DESERIALIZE_RESIZEABLE));
  run(to, "SELECT * FROM t");
  run(to, "INSERT INTO t VALUES(44)");
  run(to, "SELECT * FROM t");
  p = sqlite3_serialize(to, "main", &n, 0);
  INT(n);
  RC(sqlite3_deserialize(to, "main", p, n, n, SQLITE_DESERIALIZE_READONLY));
  TRY(to, sqlite3_exec(to, "INSERT INTO t VALUES(45)", 0, 0, 0));
  run(to, "SELECT * FROM t");
  INT(sqlite3_db_readonly(to, "main"));
  RC(sqlite3_close(to));
  sqlite3_free(p);
  to = open_db(":memory:");
  p = sqlite3_serialize(to, "nosuch", &n, 0);
  INT(p == 0);
  INT(n);
  RC(sqlite3_deserialize(to, "nosuch", 0, 0, 0, 0));
  RC(sqlite3_close(to));
}

static void logs(void) {
  sqlite3 *db = open_db("w.db");
  int log = 5, ck = 5, mode;
  run(db, "PRAGMA journal_mode=wal");
  RC(sqlite3_wal_autocheckpoint(db, 0));
  run(db, "PRAGMA wal_autocheckpoint");
  run(db, "CREATE TABLE t(a); INSERT INTO t VALUES(1)");
  for (mode = -2; mode <= 4; mode++) {
    log = ck = 5;
    printf("checkpoint %d => %d", mode, sqlite3_wal_checkpoint_v2(db, 0, mode, &log, &ck));
    printf(" %d %d\n", log, ck);
  }
  TRY(db, sqlite3_wal_checkpoint_v2(db, "nosuch", 0, &log, &ck));
  RC(sqlite3_wal_checkpoint(db, "main"));
  RC(sqlite3_wal_autocheckpoint(db, 500));
  run(db, "PRAGMA wal_autocheckpoint");
  RC(sqlite3_close(db));
  INT(access("w.db-wal", F_OK));
  db = open_db("a.db");
  log = ck = 5;
  RC(sqlite3_wal_checkpoint_v2(db, 0, 0, &log, &ck));
  INT(log);
  INT(ck);
  {
    char *vfs = 0;
    unsigned v1 = 0, v2 = 0;
    RC(sqlite3_file_control(db, "main", SQLITE_FCNTL_VFSNAME, &vfs));
    STR(vfs);
    sqlite3_free(vfs);
    RC(sqlite3_file_control(db, "main", SQLITE_FCNTL_DATA_VERSION, &v1));
    run(db, "INSERT INTO t VALUES(8)");
    RC(sqlite3_file_control(db, "main", SQLITE_FCNTL_DATA_VERSION, &v2));
    INT(v1 != 0);
    RC(sqlite3_file_control(db, "main", 9999, &v2));
    RC(sqlite3_file_control(db, "nosuch", 9999, &v2));
  }
  RC(sqlite3_close(db));
}

static void filenames(void) {
  const char *params[] = {"k1", "v1", "k2", ""};
  const char *f = sqlite3_create_filename("d.db", "d.db-j", "d.db-w", 2, params);
  STR(f);
  STR(sqlite3_uri_parameter(f, "k1"));
  STR(sqlite3_uri_parameter(f, "k2"));
  STR(sqlite3_uri_parameter(f, "k3"));
  STR(sqlite3_uri_key(f, 1));
  STR(sqlite3_uri_key(f, 2));
  STR(sqlite3_filename_database(sqlite3_filename_wal(f)));
  STR(sqlite3_filename_journal(f));
  STR(sqlite3_filename_wal(f));
  sqlite3_free_filename(f);
}

int main(void) {
  opening();
  read_only();
  not_a_database();
  attached();
  images();
  logs();
  filenames();
  return 0;
}
