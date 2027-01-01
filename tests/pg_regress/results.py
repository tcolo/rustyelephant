#!/usr/bin/env python3
"""Write RESULTS.md, the scores of baseline.json and isolation/baseline.json to read.

  tests/pg_regress/results.py"""
import collections
import datetime
import json
import os

HERE = os.path.dirname(os.path.abspath(__file__))
QUIET = "(no error, but different output)"
ABORTED = "current transaction is aborted, commands ignored until end of transaction block"


def load(*path):
    with open(os.path.join(HERE, *path), encoding="utf-8") as f:
        return json.load(f)


def percent(a, b):
    # (never 100.0 for something that is not complete)
    return f"{min(100 * a / b, 99.9 if a < b else 100):.1f}%" if b else ""


def code(s):
    s = s if len(s) < 150 else s[:100] + "..."
    return "`" + s.replace("`", "'").replace("|", "\\|") + "`"


def why(s):
    """what a file fails with most often, errors first"""
    w = s.get("why", {})
    errors = [r for r in w if r not in (QUIET, ABORTED)]
    if "died" in s:
        return f"stopped: {s['died']}"
    return code(errors[0]) if errors else "different output" if w or s["file"] != "pass" else ""


def table(scores, unit):
    yield f"| Test | Identical | {unit} | Share | Most frequent error |"
    yield "|---|---|---:|---:|---|"
    for k, s in scores:
        yield f"| {k} | {'yes' if s['file'] == 'pass' else 'no'} | {s['pass']:,} / {s['total']:,} | {percent(s['pass'], s['total'])} | {why(s)} |"


def main():
    sql, iso = load("baseline.json"), load("isolation", "baseline.json")
    sums = lambda d, k: sum(s[k] for s in d.values())
    same = lambda d: sum(s["file"] == "pass" for s in d.values())
    out = [
        "# Results of PostgreSQL's own tests", "",
        f"PostgreSQL 19.0's regression and isolation tests against rustyelephant, {datetime.date.today():%-d %B %Y}.", "",
        "| Suite | Files identical | Passed | Share |", "|---|---:|---:|---:|",
        f"| Regression (SQL) | {same(sql)} of {len(sql)} | {sums(sql, 'pass'):,} of {sums(sql, 'total'):,} statements | {percent(sums(sql, 'pass'), sums(sql, 'total'))} |",
        f"| Isolation (concurrent sessions) | {same(iso)} of {len(iso)} | {sums(iso, 'pass'):,} of {sums(iso, 'total'):,} interleavings | {percent(sums(iso, 'pass'), sums(iso, 'total'))} |", "",
        "A statement passes only if its whole output is byte for byte PostgreSQL's, messages and plans included. "
        "One different statement is enough for a file not to be identical.", "",
        f"{sums(sql, 'order')} more statements return the right rows in another order, which SQL allows; they count as not passed.", "",
        "This file is written by `tests/pg_regress/results.py` from the two `baseline.json`. [README.md](README.md) says how to run the tests.", "",
        "## How far the regression files are", "", "| Statements passed | Files |", "|---|---:|",
    ]
    share = [(s["pass"] / s["total"] if s["total"] else 1) if s["file"] != "pass" else 2 for s in sql.values()]
    for name, low, high in (("identical", 2, 3), ("95% and more", .95, 2), ("90% to 95%", .9, .95), ("75% to 90%", .75, .9), ("50% to 75%", .5, .75), ("less than 50%", 0, .5)):
        out.append(f"| {name} | {sum(low <= x < high for x in share)} |")
    for title, d, unit in (("regression files", sql, "Statements"), ("isolation tests", iso, "Interleavings")):
        most = sorted(d.items(), key=lambda x: x[1]["pass"] - x[1]["total"])[:20]
        out += ["", f"## Where most is missing: {title}", "", f"| Test | Not passed | {unit} | Share | Most frequent error |", "|---|---:|---:|---:|---|"]
        out += [f"| {k} | {s['total'] - s['pass']:,} | {s['pass']:,} / {s['total']:,} | {percent(s['pass'], s['total'])} | {why(s)} |" for k, s in most]
    count, files = collections.Counter(), collections.Counter()
    for s in sql.values():
        for r, n in s.get("why", {}).items():
            count[r] += n
            files[r] += 1
    out += ["", "## Most frequent reasons in the regression files", "",
            f"{count[QUIET]:,} statements fail without an error, with different output (often a plan of EXPLAIN or a different message). "
            f"{count[ABORTED]:,} only follow an earlier error in their transaction. The errors of the others:", "",
            "| Statements | Files | Error |", "|---:|---:|---|"]
    out += [f"| {n} | {files[r]} | {code(r)} |" for r, n in count.most_common(42) if r not in (QUIET, ABORTED)]
    out += ["", "## All regression files", "", *table(sql.items(), "Statements"), "", "## All isolation tests", "", *table(iso.items(), "Interleavings"), ""]
    with open(os.path.join(HERE, "RESULTS.md"), "w", encoding="utf-8", newline="\n") as f:
        f.write("\n".join(out))


if __name__ == "__main__":
    main()
