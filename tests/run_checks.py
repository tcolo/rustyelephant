#!/usr/bin/env python3
"""Run the checks of tests/ as CI does: each one gets a rustyelephant of its
own and, where it compares, a PostgreSQL 19 of its own.

  tests/run_checks.py                         # all of them
  tests/run_checks.py compat driver           # some groups
  tests/run_checks.py join_check types_check  # some checks
  tests/run_checks.py --shard 1/3 driver      # a third of them
  tests/run_checks.py --list

It takes the server (cargo build --release -p rustyelephant-server), the
programs of PostgreSQL 19 (--pg, or pg_config's on the PATH) and
`pip install "psycopg[binary]" sqlalchemy psutil`. What a check prints is in
OUT/<check>.log, and so are the logs of the servers.
"""
import argparse, difflib, os, re, shutil, signal, socket, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
WINDOWS = os.name == "nt"
EXE = ".exe" if WINDOWS else ""
REF, OURS = 5433, 5440

R, O, BIN = str(REF), str(OURS), "BIN"
# name: (arguments, seconds it may take)
DRIVER = {
    # compared with PostgreSQL
    "psycopg_check": [R, O], "reflection_check": [R, O], "constraint_check": [R, O], "scan_check": [R, O],
    "views_check": [R, O], "json_check": [R, O], "bytea_check": [R, O], "copy_check": [R, O], "window_check": [R, O],
    "pipeline_check": [R, O], "sequence_check": [R, O], "schema_check": [R, O], "trigger_check": [R, O],
    "session_end_check": [R, O], "notify_check": [R, O], "function_check": [R, O], "procedure_check": [R, O], "plpgsql_check": [R, O], "merge_check": [R, O], "modifying_with_check": [R, O],
    "matview_check": [R, O, BIN], "temp_check": [R, O, BIN], "types_check": [R, O, BIN],
    # sessions against each other
    "table_lock_check": [R, O], "row_lock_check": [R, O], "partition_check": [R, O], "read_committed_check": [R, O], "serializable_check": [R, O], "plancache_check": [R, O],
    "index_check": [R, O], "upsert_check": [R, O], "fk_race_check": [R, O], "recheck_check": [R, O, "1"],
    # random statements
    "parallel_check": [R, O, "1", "400"], "join_check": [R, O], "plan_check": [R, O, "1"], "partwise_check": [R, O, "1", "300"], "part_lookup_check": [R, O, "1", "400"], "refute_check": [R, O, "1", "600"], "union_all_check": [R, O, "1", "600"], "lateral_check": [R, O, "1", "500"], "bitmap_check": [R, O, "1", "600"], "eager_check": [R, O, "1", "400"], "group_check": [R, O], "aggregate_level_check": [R, O], "frame_check": [R, O],
    "spill_check": [R, O], "index_only_check": [R, O], "column_follow_check": [R, O, "1"], "basic_check": [R, O, "1"],
    "array_check": [R, O, "1"], "geo_check": [R, O, "1"], "include_check": [R, O, "1"], "temporal_check": [R, O, "1"],
    "rule_check": [R, O, "1"], "rule_mix_check": [R, O, "1"], "gin_check": [R, O, "1"], "brin_check": [R, O, "1"], "toast_check": [R, O, "1"], "large_object_check": [R, O, BIN], "tsearch_check": [R, O, "1"], "collation_check": [R, O], "encoding_check": [R, O, "1"], "regex_check": [R, O, "1"],
}
# without a PostgreSQL to compare with
ALONE = {
    "cancel_check": [O], "connection_check": [O], "ddl_race_check": [O], "concurrent_dml_check": [O], "deep_query_check": [O],
    "temporal_race": [O, "1"], "validate_race": [O, "1"], "gin_race": ["race", O, "1"], "toast_race": ["race", O, "1"], "tsearch_race": ["race", O, "1"],
    "autoanalyze_check": [BIN], "space_check": [BIN], "tablespace_check": [BIN], "checkpoint_check": [BIN], "large_transaction_check": [BIN], "restart_check": [BIN], "role_check": [BIN], "memory_check": [BIN], "stream_check": [BIN],
    "crash_and_concurrency": [BIN],
}
GROUPS = {"compat": ["compat"], "driver": list(DRIVER), "alone": list(ALONE), "dump": ["dump"], "regress": ["regress"], "isolation": ["isolation"]}


def script(name):
    if name.endswith("_race") and name in ("gin_race", "toast_race", "tsearch_race"):
        name = name.replace("_race", "_check")
    d = "storage" if name == "crash_and_concurrency" else "driver"
    return os.path.join(HERE, d, name + ".py")


def port_open(port):
    with socket.socket() as s:
        s.settimeout(1)
        return s.connect_ex(("127.0.0.1", port)) == 0


def wait_for(port, p, what):
    end = time.time() + 60
    while not port_open(port):
        if p.poll() is not None or time.time() > end:
            sys.exit(f"{what} does not start (see its log)")
        time.sleep(0.05)


class Runner:
    def __init__(self, a):
        self.a = a
        self.out = os.path.abspath(a.out)
        os.makedirs(self.out, exist_ok=True)
        self.tmp = tempfile.mkdtemp(prefix="rustyelephant-checks-")
        self.root = not WINDOWS and os.geteuid() == 0
        # (the user postgres, if this is root's: PostgreSQL does not run as root)
        self.user = ["runuser", "-u", "postgres", "--"] if self.root else []
        if self.root:
            os.chmod(self.tmp, 0o755)
        self.template = None
        # (not the bash of System32, which is that of WSL)
        self.bash = shutil.which("bash") or "bash"
        self.python = [os.path.join(HERE, "windows.py")] if WINDOWS else []
        self.env = {**os.environ, "TZ": "Europe/Madrid", "PATH": (a.pg or "") + os.pathsep + os.environ["PATH"], "PYTHONUNBUFFERED": "1", "PYTHONUTF8": "1"}
        for v in [v for v in self.env if v.startswith("PG") and v != "PGBIN"]:
            del self.env[v]

    def pg(self, program):
        return os.path.join(self.a.pg, program + EXE)

    def owned(self, name):
        d = os.path.join(self.tmp, name)
        os.mkdir(d)
        if self.root:
            shutil.chown(d, "postgres")
        return d

    def reference(self, log):
        """PostgreSQL as README.md describes the reference"""
        if not self.template:
            self.template = os.path.join(self.owned("template"), "data")
            # sorted as in C, which is what rustyelephant says of its database and
            # what lets LIKE use an index, with the letters of Unicode
            locale = ["--locale-provider=builtin", "--builtin-locale=C.UTF-8", "--locale=C", "--encoding=UTF8"] if WINDOWS or sys.platform == "darwin" else ["--locale=C.UTF-8", "--lc-collate=C"]
            subprocess.run([*self.user, self.pg("initdb"), "-U", "postgres", "-A", "trust", "--no-sync", *locale, "-D", self.template], check=True, stdout=subprocess.DEVNULL, env=self.env)
            with open(os.path.join(self.template, "postgresql.conf"), "a") as f:
                f.write(f"\nport = {REF}\nTimeZone = 'Europe/Madrid'\nfsync = off\n")
                # (serializable_check takes more of these locks on a fast machine
                # than PostgreSQL has room for by default)
                f.write("max_pred_locks_per_transaction = 1024\n")
                if not WINDOWS:
                    f.write("unix_socket_directories = '/tmp'\n")
        self.n = getattr(self, "n", 0) + 1
        data = os.path.join(self.owned(f"ref{self.n}"), "data")
        if WINDOWS:
            shutil.copytree(self.template, data)
        else:
            subprocess.run([*self.user, "cp", "-R", self.template, data], check=True)
        # pg_ctl drops the rights of an administrator on Windows
        subprocess.run([*self.user, self.pg("pg_ctl"), "-D", data, "-w", "-l", os.path.join(os.path.dirname(data), "log"), "start"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=self.env)
        subprocess.run([self.pg("psql"), "-X", "-q", "-h", "127.0.0.1", "-p", R, "-U", "postgres", "-c", "create database u8 template template0 encoding 'UTF8'"], check=True, env=self.env)
        return data

    def stop_reference(self, data, name):
        subprocess.run([*self.user, self.pg("pg_ctl"), "-D", data, "-m", "immediate", "stop"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=self.env)
        shutil.copy(os.path.join(os.path.dirname(data), "log"), os.path.join(self.out, f"{name}.postgresql.log"))
        shutil.rmtree(os.path.dirname(data), ignore_errors=True)

    def activity(self, port, log):
        """what the sessions of a server do while a check hangs, into its log"""
        q = "select pid, state, wait_event_type, wait_event, pg_blocking_pids(pid), now() - state_change as since, left(query, 200) as query from pg_stat_activity where pid <> pg_backend_pid() and state is not null"
        log.write(f"\nno end: the sessions of port {port}\n")
        log.flush()
        try:
            subprocess.run([self.pg("psql"), "-X", "-h", "127.0.0.1", "-p", str(port), "-U", "postgres", "-c", q], stdout=log, stderr=log, env={**self.env, "PGCONNECT_TIMEOUT": "10"}, timeout=30)
        except subprocess.TimeoutExpired:
            log.write("no answer\n")
            log.flush()

    def check(self, name):
        """the exit status of the check, or what kept it from having one"""
        a, env, limit = self.a, dict(self.env), a_limit(name, self.a.timeout)
        for port in (REF, OURS):
            if port_open(port):
                sys.exit(f"port {port} is in use")
        compares = name in DRIVER or name in ("compat", "dump")
        own = compares or O in ALONE.get(name, [])
        if name == "compat":
            cmd = [self.bash, os.path.join(HERE, "compat", "run.sh").replace("\\", "/")]
            env.update(OUT=os.path.join(self.out, "compat").replace("\\", "/"), PYTHON=sys.executable.replace("\\", "/"))
        elif name == "dump":
            cmd, own = [self.bash, os.path.join(HERE, "dump", "run.sh")], False
            env.update(OUT=os.path.join(self.out, "dump"), OXIDE_BIN=a.server)
        elif name in ("regress", "isolation"):
            baseline = os.path.join(HERE, "pg_regress", *(["isolation"] if name == "isolation" else []), "baseline.json")
            cmd = [sys.executable, os.path.join(HERE, "pg_regress", "run.py"), "--psql", self.pg("psql"), "--server", a.server, "--check", baseline, "--out", os.path.join(self.out, name)]
            if name == "isolation":
                cmd += ["--isolation", "--isolationtester", a.isolationtester]
        else:
            cmd = [sys.executable, *self.python, script(name), *[a.server if x == BIN else x for x in (DRIVER.get(name) or ALONE[name])]]
        ref = self.reference(name) if compares else None
        server = None
        try:
            if own:
                with open(os.path.join(self.out, f"{name}.server.log"), "w") as log:
                    # (some statements of compat need more than a small machine gives them)
                    memory = ["--max-memory", "7000", "--statement-memory", "4000"] if name == "compat" else []
                    server = subprocess.Popen([a.server, "-p", O, *memory, "-D", os.path.join(self.tmp, f"own-{name}")], stdout=log, stderr=log, env=env)
                wait_for(OURS, server, "rustyelephant")
            with open(os.path.join(self.out, f"{name}.log"), "w") as log:
                p = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT, env=env, cwd=ROOT, start_new_session=not WINDOWS)
                try:
                    status = p.wait(limit)
                except subprocess.TimeoutExpired:
                    for port, there in ((REF, ref), (OURS, server)):
                        if there:
                            self.activity(port, log)
                    if WINDOWS:
                        subprocess.run(["taskkill", "/F", "/T", "/PID", str(p.pid)], stdout=subprocess.DEVNULL)
                    else:
                        os.killpg(p.pid, signal.SIGKILL)
                    p.wait()
                    status = f"no end after {limit} s"
            if server and server.poll() is not None:
                status = f"the server ended with {server.returncode}"
            return status
        finally:
            if server:
                server.kill()
                server.wait()
                shutil.rmtree(os.path.join(self.tmp, f"own-{name}"), ignore_errors=True)
            if ref:
                self.stop_reference(ref, name)


def a_limit(name, seconds):
    return seconds * 3 if name in ("compat", "dump", "regress", "isolation") else seconds


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("checks", nargs="*", help="groups (" + ", ".join(GROUPS) + ") or checks")
    ap.add_argument("--server", default=os.path.join(ROOT, "target", "release", "rustyelephant-server" + EXE))
    ap.add_argument("--pg", help="directory of PostgreSQL 19's programs")
    ap.add_argument("--isolationtester", help="the program, for the group isolation (without it, all but that run)")
    ap.add_argument("--out", default=os.path.join(tempfile.gettempdir(), "rustyelephant-checks"))
    ap.add_argument("--shard", default="1/1", help="I/N: the I-th of N parts")
    ap.add_argument("--timeout", type=float, default=1200, help="seconds for a check")
    ap.add_argument("--list", action="store_true")
    a = ap.parse_args()
    if a.list:
        for g, names in GROUPS.items():
            print(f"{g}: {' '.join(names)}")
        return 0
    names = []
    for c in a.checks or [g for g in GROUPS if g != "isolation" or a.isolationtester]:
        if c not in GROUPS and c not in DRIVER and c not in ALONE:
            ap.error(f"there is no check {c}")
        names += GROUPS.get(c, [c])
    # a check that nobody listed would never run
    listed = {script(n) for n in [*DRIVER, *ALONE]}
    forgotten = [f for f in sorted(os.listdir(os.path.join(HERE, "driver"))) if f.endswith(("_check.py", "_race.py")) and os.path.join(HERE, "driver", f) not in listed]
    if forgotten:
        sys.exit(f"not in tests/run_checks.py: {' '.join(forgotten)}")
    part, parts = map(int, a.shard.split("/"))
    names = names[part - 1 :: parts]
    a.server = os.path.abspath(a.server)
    if not a.pg:
        a.pg = subprocess.run(["pg_config", "--bindir"], capture_output=True, text=True, check=True).stdout.strip()
    if any(n not in ALONE for n in names):
        v = subprocess.run([os.path.join(a.pg, "psql" + EXE), "--version"], capture_output=True, text=True, check=True).stdout
        if " 19" not in v:
            sys.exit(f"PostgreSQL 19 is needed, not {v.strip()}")
    # (the console of Windows has an encoding without most characters)
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    r, failed = Runner(a), []
    try:
        for name in names:
            start = time.time()
            status = r.check(name)
            print(f"{'ok    ' if status == 0 else 'FAILED'}  {name} ({time.time() - start:.0f} s)" + ("" if status in (0, 1) else f": {status}"), flush=True)
            if status != 0:
                failed.append(name)
                with open(os.path.join(r.out, f"{name}.log"), encoding="utf-8", errors="replace") as f:
                    print("".join("    " + l for l in f.readlines()[-40:]), flush=True)
                # ("seed 1: DIFFERENT, see diff A B")
                with open(os.path.join(r.out, f"{name}.log"), encoding="utf-8", errors="replace") as f:
                    for m in re.findall(r"see diff (\S+) (\S+)", f.read())[:2]:
                        a, b = (open(x, encoding="utf-8", errors="replace").read().split("\n") for x in m)
                        print("".join(f"    {l}\n" for l in list(difflib.unified_diff(a, b, *m, n=1, lineterm=""))[:60]), flush=True)
                for d in (name,) if name in ("compat", "dump") else ():
                    for diff in sorted(f for f in os.listdir(os.path.join(r.out, d)) if f.endswith(".diff")):
                        with open(os.path.join(r.out, d, diff), encoding="utf-8", errors="replace") as f:
                            print("".join("    " + l for l in f.readlines()[:120]), end="", flush=True)
    finally:
        shutil.rmtree(r.tmp, ignore_errors=True)
    print(f"{len(names) - len(failed)} of {len(names)} checks passed" + (f"; failed: {' '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
