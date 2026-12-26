"""BRIN indexes: random tables and conditions on every operator class,
against PostgreSQL and against a scan of the whole table, while rows are
inserted, changed and deleted and ranges are summarized and forgotten; then
writers, readers and summarizing at the same time.

usage: python3 brin_check.py REFERENCE_PORT PORT SEED [ROUNDS]
"""
import random, sys, threading, time
import psycopg

REF, OURS, SEED = map(int, sys.argv[1:4])
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 20
rnd = random.Random(SEED)


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, prepare_threshold=None, **kw)


CMP = ["<", "<=", "=", ">=", ">"]
N = 900
# type: (value from a number, classes, operators)
box = lambda n: f"(({n%97},{n%89}),({n%97+n%5},{n%89+n%7}))"
rng = lambda n: "empty" if n % 23 == 0 else f"[{n},{n + n % 9 + 1})" if n % 7 else f"[{n},)" if n % 3 else f"(,{n})"
net = lambda n: f"10.{n%5}.{n%200}.{n%250}/{(8,16,24,32)[n%4]}" if n % 11 else f"2001:db8::{n:x}/{(64,128)[n%2]}"
MM = lambda t: [f"{t}_minmax_ops", f"{t}_minmax_multi_ops", f"{t}_bloom_ops"]
TYPES = {
    "int2": (str, MM("int2"), CMP), "int4": (str, MM("int4"), CMP), "int8": (lambda n: str(n * 10**10), MM("int8"), CMP),
    "float4": (lambda n: "NaN" if n % 31 == 0 else str(n / 8), MM("float4"), CMP), "float8": (lambda n: "-Infinity" if n % 41 == 0 else str(n / 3), MM("float8"), CMP),
    "numeric": (lambda n: "NaN" if n % 37 == 0 else f"{n}.{n % 10}", MM("numeric"), CMP), "oid": (str, MM("oid"), CMP),
    "date": (lambda n: f"{1990 + n // 300}-{n // 25 % 12 + 1:02}-{n % 25 + 1:02}", MM("date"), CMP), "time": (lambda n: f"{n // 60 % 24:02}:{n % 60:02}:00", MM("time"), CMP),
    "timetz": (lambda n: f"{n // 60 % 24:02}:{n % 60:02}:00+0{n % 9}", MM("timetz"), CMP), "timestamp": (lambda n: f"2001-02-{n // 60 % 28 + 1:02} 03:{n % 60:02}", MM("timestamp"), CMP),
    "timestamptz": (lambda n: f"2001-02-{n // 60 % 28 + 1:02} 03:{n % 60:02}+02", MM("timestamptz"), CMP), "interval": (lambda n: f"{n // 30} mon {n % 30} days", MM("interval"), CMP),
    "uuid": (lambda n: f"{n:08x}-0000-0000-0000-{n * 7:012x}", MM("uuid"), CMP), "macaddr": (lambda n: f"08:00:2b:01:{n // 256:02x}:{n % 256:02x}", MM("macaddr"), CMP),
    "macaddr8": (lambda n: f"08:00:2b:01:02:03:{n // 256:02x}:{n % 256:02x}", MM("macaddr8"), CMP), "pg_lsn": (lambda n: f"{n // 100:X}/{n:X}", MM("pg_lsn"), CMP),
    "tid": (lambda n: f"({n // 10},{n % 10 + 1})", MM("tid"), CMP),
    "text": (lambda n: ("k%05d" % n) * (60 if n % 5 == 0 else 1), ["text_minmax_ops", "text_bloom_ops"], CMP), "name": (lambda n: "n%05d" % n, ["name_minmax_ops", "name_bloom_ops"], CMP),
    "bytea": (lambda n: "\\x" + f"{n:04x}" * (90 if n % 6 == 0 else 2), ["bytea_minmax_ops", "bytea_bloom_ops"], CMP), "char(6)": (lambda n: "c%d" % n, ["bpchar_minmax_ops", "bpchar_bloom_ops"], CMP),
    "varbit": (lambda n: bin(n)[2:], ["varbit_minmax_ops"], CMP), "bit(12)": (lambda n: f"{n:012b}", ["bit_minmax_ops"], CMP),
    "inet": (net, ["inet_inclusion_ops", "inet_minmax_ops", "inet_minmax_multi_ops", "inet_bloom_ops"], CMP + ["&&", "<<", "<<=", ">>", ">>="]),
    "int4range": (rng, ["range_inclusion_ops"], CMP + ["&&", "@>", "<@", "<<", ">>", "&<", "&>", "-|-"]),
    "cidr": (lambda n: f"10.{n % 5}.{n % 200}.0/24" if n % 11 else f"2001:db8:{n:x}::/48", ["inet_inclusion_ops", "inet_minmax_ops", "inet_minmax_multi_ops", "inet_bloom_ops"], CMP + ["&&", "<<", "<<=", ">>", ">>="]),
    "box": (box, ["box_inclusion_ops"], ["&&", "@>", "<@", "<<", ">>", "&<", "&>", "<<|", "|>>", "&<|", "|&>", "~="]),
}
a, b = connect(REF), connect(OURS)
bad = asked = through = 0


def both(sql):
    out = []
    for c in (a, b):
        try:
            cur = c.execute(sql)
            out.append(cur.fetchall() if cur.description else None)
        except psycopg.Error as e:
            out.append((e.sqlstate, str(e).split("\n")[0]))
    return out


def same(sql):
    global bad
    x, y = both(sql)
    if x != y:
        bad += 1
        print("DIFFERENT", sql[:300], "\n  ", str(x)[:300], "\n  ", str(y)[:300])
    return y


for round in range(ROUNDS):
    ty = rnd.choice(list(TYPES))
    make, classes, ops = TYPES[ty]
    key = rnd.choice(["primary key", ""])
    wide = rnd.choice([1, 40, 900])
    order = lambda i: i if near else rnd.randrange(N)
    near = rnd.random() < 0.7
    same("drop table if exists br cascade")
    same(f"create table br(id int {key}, v {ty}, w {ty}, pad text)")
    ids = list(range(0, N, 1))
    if rnd.random() < 0.3:
        rnd.shuffle(ids)

    def rows(ids):
        val = lambda i: "null" if rnd.random() < 0.05 else "'" + make(min(N - 1, max(0, order(i) + rnd.randrange(-3, 4)))) + "'"
        return ",".join(f"({i},{val(i)},{val(i)},repeat('x',{wide}))" for i in ids)

    cls = [rnd.choice(classes) for _ in "vw"]
    index = f"create index br_i on br using brin(v {cls[0]}, w {cls[1]}) with (pages_per_range={rnd.choice([1, 2, 5])})" + (" where id % 7 <> 3" if rnd.random() < 0.15 else "")
    before = rnd.randrange(0, N)
    same("insert into br values " + rows(ids[:before] or [N + 1]))
    same(index)
    for step in range(6):
        do = rnd.choice(["insert", "update", "delete", "new", "forget", "again", "vacuum", "key", "undo", "none"])
        if do == "insert" and before < N:
            same("insert into br values " + rows(ids[before : before + 200]))
            before += 200
        elif do == "update":
            same(f"update br set v = '{make(rnd.randrange(N))}' where id % 37 = {rnd.randrange(37)}")
        elif do == "delete":
            same(f"delete from br where id between {(x := rnd.randrange(N))} and {x + 60}")
        elif do == "new":
            both("select brin_summarize_new_values('br_i')")
        elif do == "forget":
            both(f"select brin_desummarize_range('br_i', {rnd.randrange(8)})")
        elif do == "again":
            both(f"select brin_summarize_range('br_i', {rnd.randrange(8)})")
        elif do == "vacuum":
            both("vacuum analyze br")
        elif do == "key":
            same(f"update br set id = id + 5000 where id % 41 = {rnd.randrange(41)}")
        elif do == "undo":
            for c in (a, b):
                with c.transaction(force_rollback=True):
                    c.execute(f"update br set v = '{make(1)}', w = null")
        for _ in range(12):
            def cond():
                c, v = rnd.choice("vw"), make(rnd.randrange(N))
                k = rnd.random()
                if k < 0.1:
                    return f"{c} is {rnd.choice(['', 'not '])}null"
                if k < 0.2 and "=" in ops:
                    return f"{c} in (" + ", ".join(f"'{make(rnd.randrange(N))}'::{ty}" for _ in range(rnd.randrange(1, 5))) + ")"
                op = rnd.choice(ops)
                if ty == "int4range" and op == "@>" and k < 0.5:
                    return f"{c} @> {rnd.randrange(N)}"
                if ty == "box" and op == "@>" and k < 0.5:
                    return f"{c} @> point '({rnd.randrange(97)},{rnd.randrange(89)})'"
                if ty in ("int2", "int4", "int8", "float4", "float8") and k < 0.4:
                    other = rnd.choice(["int2", "int4", "int8"] if ty[0] == "i" else ["float4", "float8"])
                    return f"{c} {op} '{rnd.randrange(N) if ty != 'int8' else rnd.randrange(30000)}'::{other}"
                if ty == "char(6)":
                    return f"{c} {op} '{v}'::{rnd.choice(['bpchar', 'char(6)', 'char(9)'])}"
                if ty == "inet" and k < 0.5 and op in CMP:
                    return f"{c}::cidr::inet {op} '{v}'::inet" if k < 0.2 else f"{c} {op} network('{v}')"
                return f"{c} {op} '{v}'::{ty}"
            where = " and ".join(cond() for _ in range(rnd.choice([1, 1, 2, 3])))
            if "where" in index:
                where += " and id % 7 <> 3"
            sql = f"select id from br where {where} order by id"
            for c in (a, b):
                c.execute("set enable_seqscan = off; set enable_indexscan = off")
            y = same(sql)
            asked += 1
            through += "br_i" in str(b.execute("explain " + sql).fetchall())
            b.execute("set enable_seqscan = on; set enable_bitmapscan = off")
            z = b.execute(sql).fetchall()
            b.execute("reset enable_bitmapscan")
            if z != y:
                bad += 1
                print("INDEX DIFFERS FROM SCAN", index, sql[:300], str(y)[:200], str(z)[:200])
print(f"seed {SEED}: {asked} queries, {through} through the index, {bad} differences")

# writers, readers and summarizing at the same time
b.execute("drop table if exists br cascade")
b.execute("create table br(id int primary key, v int, r int4range)")
b.execute("insert into br select g * 10, g, int4range(g, g + 3) from generate_series(1, 3000) g")
b.execute("create index br_i on br using brin(v, v int4_minmax_multi_ops, r) with (pages_per_range = 1)")
b.execute("create index br_b on br using brin(v int4_bloom_ops) with (pages_per_range = 2)")
end, wrong, done = time.time() + 12, [], [0, 0, 0]


def run(f, n):
    r = random.Random(SEED * 100 + n)
    c = connect(OURS)
    c.execute("set enable_seqscan = off; set enable_indexscan = off")
    while time.time() < end:
        try:
            f(c, r)
        except (psycopg.errors.SerializationFailure, psycopg.errors.UniqueViolation, psycopg.errors.DeadlockDetected):
            pass
        except psycopg.Error as e:
            wrong.append(str(e))
            return


def write(c, r):
    level = r.choice(["read committed", "repeatable read"])
    with c.transaction(force_rollback=r.random() < 0.2):
        c.execute(f"set transaction isolation level {level}")
        c.execute("select count(*) from br where id < 5")
        for _ in range(r.randrange(1, 5)):
            v = r.randrange(-(10**6), 10**6)
            if r.random() < 0.5:
                c.execute(f"insert into br values ({r.randrange(60000)}, {v}, int4range({v}, {v + 2}))")
            else:
                c.execute(f"update br set v = {v}, r = int4range({v}, {v + 2}) where id = {r.randrange(3000) * 10}")
        if r.random() < 0.2:
            time.sleep(0.02)
    done[0] += 1


def read(c, r):
    with c.transaction():
        c.execute("set transaction isolation level repeatable read")
        lo = r.randrange(-(10**6), 10**6)
        c.execute("set local enable_seqscan = on; set local enable_bitmapscan = off")
        all = c.execute("select id, v from br").fetchall()
        c.execute("set local enable_seqscan = off; set local enable_bitmapscan = on")
        some = r.choice(all)[1]
        for where, want in [(f"v between {lo} and {lo + 9000}", [i for i, v in all if lo <= v <= lo + 9000]), (f"v = {some}", [i for i, v in all if v == some]), (f"r @> {some}", [i for i, v in all if v <= some < v + (3 if v < 3001 and v > 0 else 2)])]:
            got = [x[0] for x in c.execute(f"select id from br where {where}").fetchall()]
            if where[0] == "v" and sorted(got) != sorted(want) or where[0] == "r" and some not in range(0, 3004) and sorted(got) != sorted(want):
                wrong.append(f"{where}: {len(got)} rows, not {len(want)}")
    done[1] += 1


def tidy(c, r):
    c.execute(r.choice(["select brin_summarize_new_values('br_i')", f"select brin_desummarize_range('br_i', {r.randrange(20)})", f"select brin_summarize_range('br_b', {r.randrange(20)})", "vacuum br", f"select brin_desummarize_range('br_b', {r.randrange(20)})"]))
    done[2] += 1
    time.sleep(0.01)


threads = [threading.Thread(target=run, args=(f, n)) for n, f in enumerate([write, write, write, read, read, tidy, tidy])]
[t.start() for t in threads]
[t.join() for t in threads]
print(f"{done[0]} writes, {done[1]} looks, {done[2]} times summarized or forgotten: {len(wrong)} wrong", wrong[:3])
sys.exit(bool(bad or wrong))
