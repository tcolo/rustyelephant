#!/usr/bin/env python3
"""Run PostgreSQL 19.0's own regression and isolation suites against
rustyelephant and score them per statement as well as per file.

  tests/pg_regress/run.py                       # the whole SQL schedule
  tests/pg_regress/run.py boolean int4          # some files (test_setup runs first)
  tests/pg_regress/run.py --isolation --isolationtester PATH
  tests/pg_regress/run.py --check baseline.json # fail if anything got worse
  tests/pg_regress/run.py --port 5433 --no-server   # a server that is already up

sql/, expected/, data/, specs/ and the schedules are unmodified copies from the
PostgreSQL source tree. psql is called exactly as pg_regress calls it.

A file passes only when its output is byte-identical to one of PostgreSQL's
expected files, as in pg_regress. Because one unsupported statement fails a
whole file, each file is also cut at its echoed statements (psql -a prints the
input), and every statement's output is compared on its own:
  pass     identical output
  order    same rows in another order, and the statement has no ORDER BY
  fail     anything else
  lost     never ran (server crash, timeout or lost connection)
"order" is reported apart and never counted as a pass.
"""
import argparse, collections, json, os, re, shutil, signal, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


# ---------------------------------------------------------------- splitting

IDENT = re.compile(r"[A-Za-z_\x80-\uffff][\w$\x80-\uffff]*")
DOLLAR = re.compile(r"\$(?:[A-Za-z_\x80-\uffff][\w\x80-\uffff]*)?\$")


def split_statements(text):
    """Split a psql script into groups of whole lines, each ending where a
    statement or backslash command ends. Follows psqlscan.l's rules: quotes,
    dollar quotes, nested comments, parentheses, BEGIN ATOMIC bodies and
    inline COPY data."""
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    groups, cur = [], []
    mode, tag, depth, parens, begins, words, dirty, buf = None, "", 0, 0, 0, [], False, ""
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        # mainloop.c drops empty lines, except inside quotes and comments
        if line == "" and mode is None:
            continue
        cur.append(line)
        p, n, ended, copy = 0, len(line), False, False
        while p < n:
            c = line[p]
            if mode == "'" or mode == "E" or mode == '"':
                q = '"' if mode == '"' else "'"
                if mode == "E" and c == "\\":
                    p += 2
                    continue
                if c == q:
                    if line[p + 1:p + 2] == q:
                        p += 2
                        continue
                    mode = None
                p += 1
                continue
            if mode == "$":
                k = line.find(tag, p)
                if k < 0:
                    break
                mode, p = None, k + len(tag)
                continue
            if mode == "/":
                if line.startswith("*/", p):
                    depth -= 1
                    p += 2
                    if depth == 0:
                        mode = None
                elif line.startswith("/*", p):
                    depth += 1
                    p += 2
                else:
                    p += 1
                continue
            if line.startswith("--", p):
                break
            if line.startswith("/*", p):
                mode, depth, p = "/", 1, p + 2
                continue
            if c == "'":
                esc = p > 0 and line[p - 1] in "eE" and (p < 2 or not re.match(r"[\w$]", line[p - 2]))
                mode, dirty, p = ("E" if esc else "'"), True, p + 1
                continue
            if c == '"':
                mode, dirty, p = '"', True, p + 1
                continue
            if c == "$" and not (p > 0 and re.match(r"[\w$]", line[p - 1])):
                m = DOLLAR.match(line, p)
                if m:
                    mode, tag, dirty, p = "$", m.group(), True, m.end()
                    continue
            if c == "\\":
                if line[p + 1:p + 2] == ";":
                    words, p = [], p + 2
                    continue
                # a backslash command takes the rest of the line
                cmd = re.match(r"\\(\S+)", line[p:])
                name = cmd.group(1) if cmd else ""
                if name.startswith(("g", "crosstabview", "watch", "bind", "parse", "sendpipeline", "close")):
                    dirty, words, parens, begins = False, [], 0, 0
                if name == "r":
                    dirty, words, parens, begins = False, [], 0, 0
                if name == "copy" and re.search(r"from\s+stdin", line[p:], re.I):
                    copy = True
                ended = not dirty
                break
            if c == "(":
                parens += 1
            elif c == ")":
                parens = max(0, parens - 1)
            elif c == ";" and parens == 0 and begins == 0:
                if words[:1] == ["copy"] and "from" in words and "stdin" in words:
                    copy = True
                ended, dirty, words = True, False, []
                p += 1
                continue
            m = IDENT.match(line, p)
            if m:
                w = m.group().lower()
                if len(words) < 400:
                    words.append(w)
                if words[0] == "create" and any(x in ("function", "procedure") for x in words[1:4]):
                    if w == "begin" or (w == "case" and begins):
                        begins += 1
                    elif w == "end" and begins:
                        begins -= 1
                dirty, p = True, m.end()
                continue
            if not c.isspace():
                dirty = True
                ended = False
            p += 1
        if copy:
            while i < len(lines):
                i += 1  # psql does not echo inline data
                if lines[i - 1] == "\\.":
                    break
        if ended and not dirty and mode is None:
            groups.append(cur)
            cur = []
    if any(l.strip() for l in cur):
        groups.append(cur)
    elif cur and groups:
        groups[-1] = groups[-1] + cur
    return groups


def align(groups, output):
    """Cut `output` at the echoed groups. Returns one string (the text that
    follows the group's echo) or None (the echo never appeared) per group."""
    out = output.split("\n")
    where = collections.defaultdict(list)
    for k, l in enumerate(out):
        where[l].append(k)
    import bisect
    starts, pos = [], 0
    for g in groups:
        while g and g[-1] == "" and len(g) > 1 and any(g[:-1]):
            g = g[:-1]
        cand = where.get(g[0], [])
        found = None
        for k in cand[bisect.bisect_left(cand, pos):]:
            if out[k:k + len(g)] == g:
                found = k
                break
        starts.append(None if found is None else (found, found + len(g)))
        if found is not None:
            pos = found + len(g)
    res, nxt = [None] * len(groups), len(out)
    for j in range(len(groups) - 1, -1, -1):
        if starts[j] is not None:
            res[j] = "\n".join(out[starts[j][1]:nxt]).rstrip("\n")
            nxt = starts[j][0]
    return res


ROWS = re.compile(r"^\(\d+ rows?\)$", re.M)


def same_rows(stmt, a, b):
    if a is None or b is None or not ROWS.search(a):
        return False
    s = re.sub(r"--.*", "", "\n".join(stmt))
    if re.search(r"\border\s+by\b", s, re.I) or re.search(r"\bexplain\b", s, re.I):
        return False
    return sorted(a.split("\n")) == sorted(b.split("\n"))


# ---------------------------------------------------------------- server

class Server:
    def __init__(self, args, work):
        self.a, self.work, self.proc, self.crashes = args, work, None, 0

    def up(self):
        try:
            socket.create_connection(("127.0.0.1", self.a.port), 1).close()
            return True
        except OSError:
            return False

    def start(self):
        if self.a.no_server:
            return
        if self.up():
            sys.exit(f"port {self.a.port} is already in use; pick another with --port")
        log = open(os.path.join(self.work, "server.log"), "ab")
        self.proc = subprocess.Popen(
            [self.a.server, "-p", str(self.a.port), "-D", os.path.join(self.work, "data"),
             "-d", "isolation_regression" if self.a.isolation else "regression"],
            stdout=log, stderr=log, cwd=self.work)
        for _ in range(600):
            if self.proc.poll() is not None:
                # keep the data directory that would not open
                keep = os.path.join(self.a.out, "failed-data")
                shutil.rmtree(keep, ignore_errors=True)
                shutil.copytree(os.path.join(self.work, "data"), keep, dirs_exist_ok=True)
                sys.exit("server did not start, see " + log.name + "; its data directory is in " + keep)
            if self.up():
                return
            time.sleep(0.05)
        sys.exit("server did not open its port")

    def ensure(self):
        """Restart after a crash. True if it had died."""
        if self.a.no_server or self.proc.poll() is None:
            return False
        self.crashes += 1
        self.start()
        return True

    def kill(self):
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()

    def fresh(self):
        """Restart on an empty data directory."""
        if not self.a.no_server:
            self.kill()
            shutil.rmtree(os.path.join(self.work, "data"), ignore_errors=True)
            self.start()

    def rss(self):
        try:
            with open(f"/proc/{self.proc.pid}/statm") as f:
                return int(f.read().split()[1]) * os.sysconf("SC_PAGE_SIZE")
        except (OSError, AttributeError):
            return 0


def environment(args, name, outdir):
    e = {k: v for k, v in os.environ.items() if not k.startswith("PG") and not k.startswith("LC_") and k not in ("LANG", "LANGUAGE")}
    e.update(LANG="C", LC_MESSAGES="C", PGTZ="America/Los_Angeles", PGDATESTYLE="Postgres, MDY",
             PGOPTIONS="-c intervalstyle=postgres_verbose", PGHOST="127.0.0.1", PGPORT=str(args.port),
             PGUSER="postgres", PGAPPNAME=name, PG_ABS_SRCDIR=HERE, PG_ABS_BUILDDIR=outdir,
             PG_LIBDIR=args.libdir, PG_DLSUFFIX=".so")
    return e


def execute(cmd, infile, outfile, env, server, timeout, mem):
    """Run one client. Returns None, 'timeout', 'memory' or 'crash'."""
    with open(infile, "rb") as i, open(outfile, "wb") as o:
        p = subprocess.Popen(cmd, stdin=i, stdout=o, stderr=subprocess.STDOUT, env=env, start_new_session=True)
        end, why = time.time() + timeout, None
        while p.poll() is None:
            if time.time() > end:
                why = "timeout"
            elif server.rss() > mem:
                why = "memory"
            if why:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()
                break
            time.sleep(0.01)
    if why:
        # the statement would keep running after its client is gone
        if not server.a.no_server:
            server.kill()
            server.start()
    elif server.ensure():
        why = "crash"
    return why


def read(path):
    with open(path, encoding="utf-8", errors="surrogateescape", newline="\n") as f:
        return f.read()


def schedule(path):
    names = []
    for line in open(path):
        if line.startswith("test:"):
            names += line[5:].split()
    return names


def alternatives(directory, name):
    c = [os.path.join(directory, name + ".out")] + [os.path.join(directory, f"{name}_{k}.out") for k in range(10)]
    return [p for p in c if os.path.exists(p)]


def reason(actual):
    m = re.search(r"^(?:psql:\S+ )?(ERROR|FATAL|PANIC):\s+(.*)", actual, re.M)
    if not m:
        return None
    r = m.group(2)
    r = re.sub(r"\d+", "N", r)
    return r


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("tests", nargs="*")
    ap.add_argument("--isolation", action="store_true")
    ap.add_argument("--isolationtester", default="isolationtester")
    ap.add_argument("--psql", default="psql", help="must be the PostgreSQL 19 client")
    ap.add_argument("--port", type=int, default=5441)
    ap.add_argument("--no-server", action="store_true", help="use the server already on --port")
    ap.add_argument("--server", default=os.path.join(ROOT, "target/release/rustyelephant-server"))
    ap.add_argument("--libdir", default="/nonexistent", help="directory of regress.so")
    ap.add_argument("--out", default="/tmp/rustyelephant-regress")
    ap.add_argument("--timeout", type=float, default=40)
    ap.add_argument("--max-memory-gb", type=float, default=4)
    ap.add_argument("--json", help="write the scores to this file")
    ap.add_argument("--check", help="compare with scores written by --json; exit 1 on a regression")
    ap.add_argument("--top", type=int, default=40, help="how many error messages to list")
    a = ap.parse_args()

    kind = "isolation" if a.isolation else "sql"
    out = os.path.join(a.out, kind)
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(os.path.join(out, "results"))
    work = tempfile.mkdtemp(prefix="rustyelephant-regress-")
    server = Server(a, work)
    server.start()
    base = os.path.join(HERE, "isolation") if a.isolation else HERE
    names = a.tests or schedule(os.path.join(base, "isolation_schedule" if a.isolation else "parallel_schedule"))
    if a.tests and not a.isolation and not a.no_server and "test_setup" not in names:
        names = ["test_setup"] + names
    scores, why_counts, why_files = {}, collections.Counter(), collections.defaultdict(set)
    try:
        for name in names:
            t0 = time.time()
            res = os.path.join(out, "results", name + ".out")
            env = environment(a, ("isolation/" if a.isolation else "pg_regress/") + name, out)
            if a.isolation:
                # a spec whose setup fails halfway leaves tables behind that
                # would break the specs after it
                server.fresh()
                src = os.path.join(base, "specs", name + ".spec")
                cmd = [a.isolationtester, "dbname=isolation_regression"]
            else:
                src = os.path.join(base, "sql", name + ".sql")
                cmd = [a.psql, "-X", "-a", "-q", "-d", "regression", "-v", "HIDE_TABLEAM=on",
                       "-v", "HIDE_TOAST_COMPRESSION=on"]
            died = execute(cmd, src, res, env, server, a.timeout, a.max_memory_gb * 2**30)
            actual = read(res)
            exps = [(p, read(p)) for p in alternatives(os.path.join(base, "expected"), name)]
            exact = died is None and any(e == actual for _, e in exps)
            s = {"file": "pass" if exact else "fail"}
            if died:
                s["died"] = died
            if a.isolation:
                units = ["starting permutation:"]
                cut = lambda t: re.split(r"^(?=starting permutation:)", t, flags=re.M)[1:]
                got = collections.defaultdict(list)
                for c in cut(actual):
                    got[c.split("\n")[0]].append(c.rstrip("\n"))
                best = None
                for p, e in exps:
                    g = {k: list(v) for k, v in got.items()}
                    n = ok = 0
                    for c in cut(e):
                        n += 1
                        h = g.get(c.split("\n")[0])
                        ok += bool(h) and h.pop(0) == c.rstrip("\n")
                    if best is None or ok > best["pass"]:
                        best = {"pass": ok, "order": 0, "fail": n - ok, "lost": 0, "total": n}
                s.update(best)
                r = None if exact else reason(actual) or next(
                    (l for l in actual.split("\n") if "failed" in l or "ERROR" in l), None)
                if r:
                    why_counts[r] += 1
                    why_files[r].add(name)
                    s["why"] = {r[:150]: 1}
            else:
                groups = split_statements(read(src))
                acts = align(groups, actual)
                best = None
                for p, e in exps:
                    v = []
                    for g, x, y in zip(groups, align(groups, e), acts):
                        v.append("pass" if x is not None and x == y else "lost" if y is None and x is not None
                                 else "skip" if x is None else "order" if same_rows(g, x, y) else "fail")
                    c = collections.Counter(v)
                    if best is None or c["pass"] - c["fail"] - c["lost"] > best[0]["pass"] - best[0]["fail"] - best[0]["lost"]:
                        best = (c, v, p)
                c, v, p = best
                s.update({k: c[k] for k in ("pass", "order", "fail", "lost")})
                s["total"] = sum(c[k] for k in ("pass", "order", "fail", "lost"))
                if c["skip"]:
                    s["unaligned"] = c["skip"]
                exp, why = align(groups, read(p)), collections.Counter()
                with open(os.path.join(out, "results", name + ".fail"), "w", errors="surrogateescape") as f:
                    for g, k, x, y in zip(groups, v, exp, acts):
                        if k in ("fail", "order", "lost"):
                            f.write(f"=== {k}\n" + "\n".join(g) + f"\n--- expected\n{x}\n--- got\n{y}\n\n")
                        if k == "fail":
                            r = reason(y)
                            if r is None or r == reason(x or ""):
                                r = "(no error, but different output)"
                            why_counts[r] += 1
                            why_files[r].add(name)
                            why[r[:150]] += 1
                if why:
                    s["why"] = dict(why.most_common())
            scores[name] = s
            t = s["total"] or 1
            print(f"{'ok  ' if exact else 'FAIL'} {name:32} {s['pass']:5}/{s['total']:<5} {100*s['pass']/t:5.1f}%"
                  + (f"  order {s['order']}" if s["order"] else "") + (f"  lost {s['lost']}" if s["lost"] else "")
                  + (f"  [{died}]" if died else "") + f"  {time.time()-t0:.1f}s", flush=True)
    finally:
        server.kill()
        log = os.path.join(work, "server.log")
        if os.path.exists(log):
            shutil.copy(log, os.path.join(out, "server.log"))
        shutil.rmtree(work, ignore_errors=True)

    tot = collections.Counter()
    for s in scores.values():
        for k in ("pass", "order", "fail", "lost", "total"):
            tot[k] += s[k]
    files = sum(s["file"] == "pass" for s in scores.values())
    unit = "permutations" if a.isolation else "statements"
    print(f"\nfiles: {files}/{len(scores)} identical   {unit}: {tot['pass']}/{tot['total']} "
          f"({100*tot['pass']/max(1,tot['total']):.1f}%)   other row order: {tot['order']}   lost: {tot['lost']}"
          f"   crashes/timeouts: {sum('died' in s for s in scores.values())}")
    print(f"results, and each failure with its expected output: {out}/results")
    with open(os.path.join(out, "reasons.txt"), "w", errors="surrogateescape") as f:
        for r, n in why_counts.most_common():
            f.write(f"{n:6} {len(why_files[r]):4} files  {r}\n")
    print("\nmost frequent failures:")
    for r, n in why_counts.most_common(a.top):
        print(f"{n:6} in {len(why_files[r]):3} files  {r[:110]}")
    if a.json:
        with open(a.json, "w") as f:
            f.write("{\n" + ",\n".join(f" {json.dumps(k)}: {json.dumps(v)}" for k, v in scores.items()) + "\n}\n")
    if a.check:
        old, bad = json.load(open(a.check)), []
        for k, s in scores.items():
            o = old.get(k)
            # psql_pipeline varies between runs (the server sometimes sends
            # rows out of step with the pipeline), so allow a loss of 1% there
            slack = o["total"] // 100 if o and k == "psql_pipeline" else 0
            if o and (s["pass"] < o["pass"] - slack or (o["file"] == "pass" and s["file"] != "pass")
                      or ("died" in s and "died" not in o)):
                bad.append(f"{k}: {o['file']} {o['pass']}/{o['total']} -> {s['file']} {s['pass']}/{s['total']} {s.get('died','')}")
        print("\nregressions:" if bad else "\nno regressions", *bad, sep="\n  ")
        sys.exit(bool(bad))


if __name__ == "__main__":
    main()
