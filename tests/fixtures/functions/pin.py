"""Answer cases.txt with SQLite 3.54.1, for tests/functions_user_v17.rs
and tests/collations_user_v17.rs.

usage: python3 -I pin.py cases.txt > expected.txt    (needs apsw==3.54.1.0)

The cases files hold one directive a line:
  # name          a new database, with no function defined
  + kind name n flags   define: kind s (scalar), i (identity), c (counter),
                  e (fails), a (aggregate), w (window), j (JSON subtype);
                  flags any of D(eterministic) O (directonly) I(nnocuous) -
  - name n        remove
  < name order    define a collation: order rev (backwards), len (by
                  length), fold (as ASCII lower case) or num (as numbers)
  > name          remove one
  ~               open a copy of the file, with nothing defined
  anything else   one SQL statement
The answer repeats each line and adds `= row` lines or `! code message`.
"""
import sys

import apsw

assert apsw.sqlite_lib_version() == "3.54.1"


def lit(v):
    if v is None:
        return "NULL"
    if isinstance(v, bytes):
        return "x'" + v.hex() + "'"
    if isinstance(v, str):
        return "'" + v + "'"
    return repr(v)


def args(a):
    return "(" + ",".join(map(lit, a)) + ")"


class Agg:
    def __init__(self):
        self.rows = []

    def step(self, *a):
        self.rows.append(a)

    def final(self):
        return "[" + "".join(map(args, self.rows)) + "]"

    def inverse(self, *a):
        assert self.rows.pop(0) == a

    value = final


FLAGS = {"D": apsw.SQLITE_DETERMINISTIC, "O": apsw.SQLITE_DIRECTONLY, "I": apsw.SQLITE_INNOCUOUS, "-": 0}


def fail(*a):
    raise ValueError("boom " + args(a))


def define(db, kind, name, n, flags):
    n = int(n)
    fl = sum(FLAGS[c] for c in flags)
    if kind == "a":
        db.create_aggregate_function(name, Agg, n, flags=fl)
    elif kind == "w":
        db.create_window_function(name, Agg, n, flags=fl)
    else:
        count = [0]

        def counter(*a):
            count[0] += 1
            return count[0]

        body = {
            "s": lambda *a: f"{name}{n}{args(a)}",
            "i": lambda *a: a[0] if a else None,
            "c": counter,
            "e": fail,
        }[kind]
        db.create_scalar_function(name, body, n, flags=fl)


def by(key):
    return lambda a, b: (key(a) > key(b)) - (key(a) < key(b))


ORDERS = {
    "rev": lambda a, b: by(lambda s: s.encode())(b, a),
    "len": by(len),
    "fold": by(lambda s: s.encode().lower()),
    "num": by(lambda s: int("0" + "".join(c for c in s if c in "0123456789"))),
}

db = None
for line in open(sys.argv[1], encoding="utf-8"):
    line = line.rstrip("\n")
    print(line)
    if not line:
        continue
    head, _, rest = line.partition(" ")
    if head == "#":
        db = apsw.Connection(":memory:")
    elif head == "<":
        name, order = rest.split()
        db.create_collation(name, ORDERS[order])
    elif head == ">":
        db.create_collation(rest, None)
    elif head == "~":
        image = db.serialize("main")
        db = apsw.Connection(":memory:")
        db.deserialize("main", image)
    elif head == "+":
        define(db, *rest.split())
    elif head == "-":
        name, n = rest.split()
        db.create_scalar_function(name, None, int(n))
    else:
        try:
            for row in db.execute(line):
                print("= " + "|".join(map(lit, row)))
        except apsw.Error as e:
            print("!", e.extendedresult, str(e))
        except ValueError as e:
            print("! 1", e)
