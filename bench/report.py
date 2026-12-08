#!/usr/bin/env python3
"""Summarise a `cargo bench` run of hipp-bench as a markdown table.

Reads criterion's `new/benchmark.json` + `new/estimates.json` under
`bench/target/criterion` (or the directory given as the first argument)
and prints one row per group: hipp's and SQLite's median time and the
ratio hipp / sqlite (above 1 means hipp is slower).

    python3 bench/report.py [criterion-dir] > results.md
"""

import json
import pathlib
import sys


def fmt_ns(ns: float) -> str:
    for unit, scale in (("s", 1e9), ("ms", 1e6), ("µs", 1e3)):
        if ns >= scale:
            return f"{ns / scale:.3g} {unit}"
    return f"{ns:.3g} ns"


def main() -> int:
    here = pathlib.Path(__file__).resolve().parent
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else here / "target" / "criterion"
    groups: dict[str, dict[str, float]] = {}
    for bench in sorted(root.glob("**/new/benchmark.json")):
        meta = json.loads(bench.read_text())
        est = json.loads((bench.parent / "estimates.json").read_text())
        groups.setdefault(meta["group_id"], {})[meta["function_id"]] = est["median"]["point_estimate"]
    if not groups:
        print(f"no criterion results under {root}", file=sys.stderr)
        return 1
    print("| benchmark | hipp | sqlite 3.54.1 | hipp / sqlite |")
    print("|---|---:|---:|---:|")
    for name in sorted(groups):
        g = groups[name]
        h, s = g.get("hipp"), g.get("sqlite")
        ratio = f"{h / s:.1f}x" if h and s else "n/a"
        print(f"| `{name}` | {fmt_ns(h) if h else 'n/a'} | {fmt_ns(s) if s else 'n/a'} | {ratio} |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
