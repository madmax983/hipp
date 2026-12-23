/*
** The variadic entry points of the interface. Each reads its arguments
** here and hands them to Rust as an array; `src/variadic.rs` exports the
** sqlite3_* names, which jump to the hipp_v_* functions below.
*/
#include <stdarg.h>
#include <stddef.h>
#include <stdlib.h>

/* One argument: `kind` says which member holds it. */
typedef struct hipp_arg {
  int kind; /* 0 integer, 1 double, 2 pointer */
  int prec; /* a string's precision, -1 for none */
  int chars; /* the precision counts characters (`!`), not bytes */
  long long i;
  double r;
  void *p;
} hipp_arg;

/* From src/printf.rs. */
char *hipp_rs_vmprintf(const char *fmt, const hipp_arg *args, int n);
char *hipp_rs_vsnprintf(int size, char *buf, const char *fmt,
                        const hipp_arg *args, int n);
void hipp_rs_str_vappendf(void *str, const char *fmt, const hipp_arg *args,
                          int n);
void hipp_rs_log(int code, const char *fmt, const hipp_arg *args, int n);
/* From src/config.rs. */
int hipp_rs_config(int op, long long i, void *p, void *q);
int hipp_rs_db_config(void *db, int op, int onoff, void *p, int *out);

/*
** Read the arguments `fmt` asks for, as SQLite's sqlite3_str_vappendf
** does: flags, a width and a precision (either may be `*`), `l` / `ll`,
** then the conversion. Returns how many were read, -1 out of memory; the
** array is the caller's to free().
*/
static int collect(const char *fmt, va_list ap, hipp_arg **out) {
  int cap = 0, n = 0;
  const char *z;
  hipp_arg *a;
  *out = 0;
  if (fmt == 0) return 0;
  for (z = fmt; *z; z++) {
    if (*z == '%' || *z == '*') cap++;
  }
  if (cap == 0) return 0;
  a = calloc((size_t)cap, sizeof(*a));
  if (a == 0) return -1;
  *out = a;
  for (z = fmt; *z; z++) {
    int longs = 0, prec = -1, chars = 0;
    if (*z != '%') continue;
    z++;
    while (*z == '-' || *z == '+' || *z == ' ' || *z == '#' || *z == '!' ||
           *z == '0' || *z == ',') {
      if (*z == '!') chars = 1;
      z++;
    }
    if (*z == '*') {
      a[n].i = va_arg(ap, int);
      n++;
      z++;
    } else {
      while (*z >= '0' && *z <= '9') z++;
    }
    if (*z == '.') {
      z++;
      if (*z == '*') {
        prec = va_arg(ap, int);
        a[n].i = prec;
        /* A negative precision means its absolute value, as in SQLite. */
        if (prec < 0) prec = prec > -2147483647 ? -prec : -1;
        n++;
        z++;
      } else {
        prec = 0;
        while (*z >= '0' && *z <= '9') {
          if (prec < 100000000) prec = prec * 10 + (*z - '0');
          z++;
        }
      }
    }
    while (*z == 'l') {
      longs++;
      z++;
    }
    switch (*z) {
      case 'd':
      case 'i':
      case 'r':
        a[n].i = longs >= 2 ? va_arg(ap, long long)
                 : longs    ? va_arg(ap, long)
                            : va_arg(ap, int);
        n++;
        break;
      case 'u':
      case 'x':
      case 'X':
      case 'o':
        a[n].i = longs >= 2 ? (long long)va_arg(ap, unsigned long long)
                 : longs    ? (long long)va_arg(ap, unsigned long)
                            : (long long)va_arg(ap, unsigned int);
        n++;
        break;
      case 'p':
        a[n].i = (long long)(size_t)va_arg(ap, void *);
        n++;
        break;
      case 'c':
        a[n].kind = 3;
        a[n].i = va_arg(ap, unsigned int);
        n++;
        break;
      case 'f':
      case 'e':
      case 'E':
      case 'g':
      case 'G':
        a[n].kind = 1;
        a[n].r = va_arg(ap, double);
        n++;
        break;
      case 's':
      case 'z':
      case 'q':
      case 'Q':
      case 'w':
      case 'j':
      case 'J':
        a[n].kind = *z == 'z' ? 4 : 2;
        a[n].prec = prec;
        a[n].chars = chars;
        a[n].p = va_arg(ap, char *);
        n++;
        break;
      case '%':
        break;
      case 'n':
        /* The count is not stored, and nothing is printed. */
        (void)va_arg(ap, int *);
        break;
      default:
        /* The output ends at a conversion SQLite does not know. */
        return n;
    }
  }
  return n;
}

char *hipp_v_vmprintf(const char *fmt, va_list ap) {
  hipp_arg *a;
  int n = collect(fmt, ap, &a);
  char *z = n < 0 ? 0 : hipp_rs_vmprintf(fmt, a, n);
  free(a);
  return z;
}

char *hipp_v_mprintf(const char *fmt, ...) {
  va_list ap;
  char *z;
  va_start(ap, fmt);
  z = hipp_v_vmprintf(fmt, ap);
  va_end(ap);
  return z;
}

char *hipp_v_vsnprintf(int size, char *buf, const char *fmt, va_list ap) {
  hipp_arg *a;
  int n;
  if (size <= 0) return buf;
  n = collect(fmt, ap, &a);
  if (n < 0) {
    buf[0] = 0;
  } else {
    hipp_rs_vsnprintf(size, buf, fmt, a, n);
  }
  free(a);
  return buf;
}

char *hipp_v_snprintf(int size, char *buf, const char *fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  hipp_v_vsnprintf(size, buf, fmt, ap);
  va_end(ap);
  return buf;
}

void hipp_v_str_vappendf(void *str, const char *fmt, va_list ap) {
  hipp_arg *a;
  int n = collect(fmt, ap, &a);
  /* (-1: Rust records the failed allocation.) */
  hipp_rs_str_vappendf(str, fmt, a, n);
  free(a);
}

void hipp_v_str_appendf(void *str, const char *fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  hipp_v_str_vappendf(str, fmt, ap);
  va_end(ap);
}

void hipp_v_log(int code, const char *fmt, ...) {
  va_list ap;
  hipp_arg *a;
  int n;
  va_start(ap, fmt);
  n = collect(fmt, ap, &a);
  if (n >= 0) hipp_rs_log(code, fmt, a, n);
  free(a);
  va_end(ap);
}

/* The verbs hipp reads arguments for; any other passes none. */
int hipp_v_config(int op, ...) {
  va_list ap;
  long long i = 0;
  void *p = 0, *q = 0;
  int rc;
  va_start(ap, op);
  switch (op) {
    case 9:  /* SQLITE_CONFIG_MEMSTATUS */
    case 17: /* SQLITE_CONFIG_URI */
      i = va_arg(ap, int);
      break;
    case 16: /* SQLITE_CONFIG_LOG */
      p = va_arg(ap, void *);
      q = va_arg(ap, void *);
      break;
    default:
      break;
  }
  rc = hipp_rs_config(op, i, p, q);
  va_end(ap);
  return rc;
}

int hipp_v_db_config(void *db, int op, ...) {
  va_list ap;
  void *p = 0;
  int onoff = -1;
  int *out = 0;
  int rc;
  va_start(ap, op);
  switch (op) {
    case 1000: /* SQLITE_DBCONFIG_MAINDBNAME */
    case 1001: /* SQLITE_DBCONFIG_LOOKASIDE */
      p = va_arg(ap, void *);
      break;
    default: /* The rest take (int, int*). */
      if (op > 1001 && op <= 1023) {
        onoff = va_arg(ap, int);
        out = va_arg(ap, int *);
      }
      break;
  }
  rc = hipp_rs_db_config(db, op, onoff, p, out);
  va_end(ap);
  return rc;
}
