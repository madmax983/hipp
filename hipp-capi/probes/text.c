/* printf, string builders, UTF-16 and the allocator. */
#include "probe.h"

#define FMT(...)                              \
  do {                                        \
    char *z_ = sqlite3_mprintf(__VA_ARGS__);  \
    printf("%d: [%s]\n", __LINE__, show(z_)); \
    sqlite3_free(z_);                         \
  } while (0)

static void formats(void) {
  char buf[8];
  int n = 0;
  FMT("%d %5d %-5d| %05d %+d % d", 1, 2, 3, 4, 5, 6);
  FMT("%lld %llu %ld %lu %u", -9223372036854775807LL - 1, 18446744073709551615ULL, -5L, 7UL, 4000000000U);
  FMT("%x %X %#x %o %#o %llx", 255, 255, 255, 8, 8, -1LL);
  FMT("%,d %,lld", 1234567, 1234567890123LL);
  FMT("%s|%10s|%-10s|%.3s|%.*s", "abc", "abc", "abc", "abcdef", 2, "xyz");
  FMT("%q %Q %Q %w", "it's", "it's", (char *)0, "a\"b");
  FMT("%s %q", (char *)0, (char *)0);
  FMT("%.4q|%#q|%#Q", "it's long", "a\nb", "a\nb");
  FMT("%f %.2f %10.3f %-10.1f| %e %.3e %g %G", 1.5, 2.345, 3.14159, 2.25, 12345.678, 0.00012, 1e20, 1e-10);
  FMT("%.15g %!.15g %!.20g %.17g", 0.1, 1.0, 0.1, 0.1);
  FMT("%f %g", 1e308 * 10, -1e308 * 10);
  FMT("%c%c %%  %5c", 'a', 'b', 'z');
  FMT("%lc", 0x20ac);
  FMT("%z", sqlite3_mprintf("%s-%d", "inner", 5));
  FMT("%p", (void *)0x1234);
  FMT("%r %r %r %r", 1, 2, 3, 11);
  FMT("%s%n%s", "ab", &n, "cd");
  FMT("%!5s|%!.2s", "\xc3\xa9", "\xc3\xa9\xc3\xa9\xc3\xa9");
  FMT("");
  FMT("%y %d", 5, 6);
  FMT("tail %");
  FMT("%*d|%-*d|%*d", 6, 42, 6, 42, -6, 42);
  FMT("%hhd %hd", 5, 6);
  STR(sqlite3_snprintf(8, buf, "%s", "0123456789"));
  STR(sqlite3_snprintf(1, buf, "%s", "0123456789"));
  buf[0] = 'q';
  buf[1] = 0;
  STR(sqlite3_snprintf(0, buf, "%s", "0123456789"));
}

static void builders(void) {
  sqlite3_str *s = sqlite3_str_new(0);
  char *z;
  INT(sqlite3_str_length(s));
  STR(sqlite3_str_value(s));
  sqlite3_str_append(s, "abcdef", 3);
  sqlite3_str_appendall(s, "XYZ");
  sqlite3_str_appendchar(s, 3, '.');
  sqlite3_str_appendf(s, "%d%s", 42, "!");
  STR(sqlite3_str_value(s));
  INT(sqlite3_str_length(s));
  sqlite3_str_truncate(s, 4);
  STR(sqlite3_str_value(s));
  INT(sqlite3_str_errcode(s));
  sqlite3_str_reset(s);
  INT(sqlite3_str_length(s));
  sqlite3_str_appendall(s, "end");
  z = sqlite3_str_finish(s);
  STR(z);
  sqlite3_free(z);
  s = sqlite3_str_new(0);
  STR(sqlite3_str_finish(s));
  sqlite3_str_free(sqlite3_str_new(0));
}

static void wide(const unsigned short *w) {
  if (!w) printf(" (null)");
  for (; w && *w; w++) printf(" %04x", *w);
  printf("\n");
}

static void utf16(void) {
  static const unsigned short name[] = {':', 'm', 'e', 'm', 'o', 'r', 'y', ':', 0};
  static const unsigned short sql[] = {'S', 'E', 'L', 'E', 'C', 'T', ' ', '\'', 0xe9, 0xd83d, 0xde00,
                                       '\'', ' ', 'A', 'S', ' ', 0xe9, ',', '?', ';', 'x', 0};
  static const unsigned short bad[] = {'S', 'E', 'L', 'E', 'C', 'T', ' ', 'n', 'o', 0};
  static const unsigned short text[] = {'h', 0x4e2d, 0xd83d, 0xde00, 0};
  sqlite3 *db = 0;
  sqlite3_stmt *s = 0;
  const void *tail = 0;
  RC(sqlite3_open16(name, &db));
  wide(sqlite3_errmsg16(db));
  RC(sqlite3_prepare16_v2(db, sql, -1, &s, &tail));
  INT((const unsigned short *)tail - sql);
  RC(sqlite3_bind_text16(s, 1, text, -1, SQLITE_STATIC));
  wide(sqlite3_column_name16(s, 0));
  STR(sqlite3_column_name(s, 0));
  RC(sqlite3_step(s));
  wide(sqlite3_column_text16(s, 0));
  INT(sqlite3_column_bytes16(s, 0));
  STR(sqlite3_column_text(s, 0));
  INT(sqlite3_column_bytes(s, 0));
  STR(sqlite3_column_text(s, 1));
  wide(sqlite3_column_text16(s, 1));
  wide(sqlite3_column_decltype16(s, 0));
  sqlite3_reset(s);
  RC(sqlite3_bind_text16(s, 1, text, 4, SQLITE_STATIC));
  sqlite3_step(s);
  STR(sqlite3_column_text(s, 1));
  sqlite3_reset(s);
  sqlite3_bind_int(s, 1, 1234);
  sqlite3_step(s);
  wide(sqlite3_column_text16(s, 1));
  INT(sqlite3_column_bytes16(s, 1));
  sqlite3_finalize(s);
  RC(sqlite3_prepare16(db, bad, -1, &s, &tail));
  wide(sqlite3_errmsg16(db));
  RC(sqlite3_prepare16_v3(db, sql, 6, 0, &s, &tail));
  INT(sqlite3_complete16(sql));
  RC(sqlite3_close(db));
}

static void memory(void) {
  char *p = sqlite3_malloc(10), *q;
  INT(p != 0);
  INT(sqlite3_msize(p) >= 10);
  INT(sqlite3_malloc(0) == 0);
  INT(sqlite3_malloc(-1) == 0);
  strcpy(p, "keep");
  q = sqlite3_realloc(p, 1000);
  STR(q);
  INT(sqlite3_memory_used() >= 1000);
  INT(sqlite3_memory_highwater(0) >= 1000);
  INT(sqlite3_realloc(q, 0) == 0);
  p = sqlite3_realloc64(0, 5);
  INT(p != 0);
  sqlite3_free(p);
  sqlite3_free(0);
  INT(sqlite3_msize(0));
  {
    unsigned char a[16] = {0};
    int i, any = 0;
    sqlite3_randomness(16, a);
    for (i = 0; i < 16; i++) any |= a[i];
    INT(any != 0);
  }
  {
    sqlite3_mutex *m = sqlite3_mutex_alloc(SQLITE_MUTEX_RECURSIVE);
    sqlite3_mutex_enter(m);
    RC(sqlite3_mutex_try(m));
    sqlite3_mutex_leave(m);
    sqlite3_mutex_leave(m);
    sqlite3_mutex_free(m);
    INT(sqlite3_mutex_alloc(SQLITE_MUTEX_STATIC_MAIN) == sqlite3_mutex_alloc(SQLITE_MUTEX_STATIC_MAIN));
    sqlite3_mutex_enter(0);
    sqlite3_mutex_leave(0);
  }
}

int main(void) {
  formats();
  builders();
  utf16();
  memory();
  return 0;
}
