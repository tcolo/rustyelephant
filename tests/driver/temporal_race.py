#!/usr/bin/env python3
"""Many sessions change the same periods at once. Afterwards no two rows may
overlap, and every referencing row has to be covered.

usage: temporal_race.py PORT SEED [SESSIONS] [STATEMENTS]"""
import os
import random
import subprocess
import sys

port, seed = sys.argv[1:3]
sessions = int(sys.argv[3]) if len(sys.argv) > 3 else 6
count = int(sys.argv[4]) if len(sys.argv) > 4 else 400
psql = [os.environ.get("PSQL", "psql"), "-X", "-q", "-h", "127.0.0.1", "-p", port, "-U", "postgres", "postgres"]


def run(sql):
    r = subprocess.run(psql + ["-At", "-c", sql], capture_output=True, text=True)
    assert r.returncode == 0, r.stderr
    return r.stdout.strip()


run("drop table if exists rc, rp, rx, ru cascade")
run("""create table rp(id int4range, v int4range, primary key (id, v without overlaps));
create table rc(id int4range, v int4range, foreign key (id, period v) references rp);
create table rx(id int, v int4range, exclude using gist (v with &&) where (id > 1));
create table ru(id int, v int, unique (v) deferrable initially deferred)""")
procs = []
for s in range(sessions):
    rnd = random.Random(f"{seed}/{s}")
    span = lambda: "'[%d,%d)'" % (a := rnd.randint(0, 60), a + rnd.randint(1, 8))
    key = lambda: "'[%d,%d)'" % (a := rnd.randint(1, 3), a + 1)
    sql = ["\\set VERBOSITY sqlstate"]
    for i in range(count):
        some = [
            lambda: f"insert into rp values ({key()},{span()});",
            lambda: f"insert into rp values ({key()},{span()}) on conflict do nothing;",
            lambda: f"insert into rc values ({key()},{span()});",
            lambda: f"insert into rx values ({rnd.randint(1, 9)},{span()});",
            lambda: f"insert into rx values ({rnd.randint(1, 9)},{span()}) on conflict do nothing;",
            lambda: f"insert into ru values ({i},{rnd.randint(0, 40)});",
            lambda: f"update rp set v = {span()} where id = {key()} and v @> {rnd.randint(0, 60)};",
            lambda: f"update rx set v = {span()} where v @> {rnd.randint(0, 60)};",
            lambda: f"update ru set v = {rnd.randint(0, 40)} where v = {rnd.randint(0, 40)};",
            lambda: f"delete from rp where id = {key()} and v @> {rnd.randint(0, 60)};",
            lambda: f"delete from rc where id = {key()} and v @> {rnd.randint(0, 60)};",
            lambda: f"delete from rx where v @> {rnd.randint(0, 60)};",
            lambda: f"delete from ru where v = {rnd.randint(0, 40)};",
        ]
        if rnd.random() < 0.4:
            sql += ["begin;"] + [rnd.choice(some)() for _ in range(rnd.randint(1, 3))] + [rnd.choice(["commit;", "commit;", "rollback;"])]
        else:
            sql.append(rnd.choice(some)())
    with open(f"/tmp/race_{s}.sql", "w") as f:
        f.write("\n".join(sql) + "\n")
# (files, not pipes: a session that waits for a full pipe keeps its locks)
for s in range(sessions):
    with open(f"/tmp/race_{s}.err", "w") as err:
        procs.append(subprocess.Popen(psql + ["-f", f"/tmp/race_{s}.sql"], stdout=subprocess.DEVNULL, stderr=err))
errors = {}
for s, p in enumerate(procs):
    p.wait(timeout=300)
    for line in open(f"/tmp/race_{s}.err").read().split("\n"):
        if "ERROR" in line:
            errors[line[-5:]] = errors.get(line[-5:], 0) + 1
# (each row overlaps itself)
checks = {
    "overlaps in the primary key": "select count(*) - (select count(*) from rp) from rp a join rp b on a.id = b.id and a.v && b.v",
    "overlaps in the exclusion constraint": "select count(*) - (select count(*) from rx where id > 1) from rx a join rx b on a.v && b.v and a.id > 1 and b.id > 1",
    "duplicates of the deferred key": "select count(*) from (select v from ru group by v having count(*) > 1) x",
    "rows that are not covered": "select count(*) from rc where not coalesce((select rc.v <@ range_agg(p.v) from rp p where p.id = rc.id and p.v && rc.v), false)",
}
bad = {k: n for k, q in checks.items() if (n := run(q)) != "0"}
print(f"seed {seed}: {sessions} sessions, rows {run('select (select count(*) from rp), (select count(*) from rc), (select count(*) from rx), (select count(*) from ru)')}, errors {errors}, {bad or 'consistent'}")
sys.exit(bool(bad))
