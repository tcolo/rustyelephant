"""Rough timing of primary-key access paths with enable_indexscan on/off.
usage: python3 index_bench.py PORT"""
import sys, time, random
import psycopg

port = int(sys.argv[1])
c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", autocommit=True)
c.execute("DROP TABLE IF EXISTS bench_orders")
c.execute("DROP TABLE IF EXISTS bench_customers")
c.execute("CREATE TABLE bench_customers (id int PRIMARY KEY, name text)")
c.execute("CREATE TABLE bench_orders (id int PRIMARY KEY, customer int, amount numeric(10,2))")
with c.transaction():
    with c.cursor() as cur:
        cur.executemany("INSERT INTO bench_customers VALUES (%s, %s)", [(i, f"c{i}") for i in range(10000)])
        cur.executemany("INSERT INTO bench_orders VALUES (%s, %s, %s)", [(i, i % 10000, i % 997) for i in range(50000)])
r = random.Random(1)
ids = [r.randrange(50000) for _ in range(300)]

def bench(label, mode):
    c.execute(f"SET enable_indexscan = {mode}")
    t = time.time()
    for i in ids:
        c.execute("SELECT amount FROM bench_orders WHERE id = %s", (i,)).fetchone()
    point = (time.time() - t) / len(ids) * 1000
    t = time.time()
    for i in ids[:100]:
        c.execute("UPDATE bench_orders SET amount = amount + 1 WHERE id = %s", (i,))
    upd = (time.time() - t) / 100 * 1000
    t = time.time()
    n = c.execute("SELECT count(*) FROM bench_orders o JOIN bench_customers cu ON cu.id = o.customer WHERE o.id < 2000").fetchone()[0]
    join = (time.time() - t) * 1000
    t = time.time()
    c.execute("SELECT sum(amount) FROM bench_orders WHERE id BETWEEN 1000 AND 1999").fetchone()
    rng = (time.time() - t) * 1000
    print(f"{label:<12} point lookup {point:8.2f} ms   update by key {upd:8.2f} ms   join 2000 rows {join:9.1f} ms ({n})   range 1000 rows {rng:7.1f} ms")

bench("index on", "on")
bench("index off", "off")
c.execute("DROP TABLE bench_orders"); c.execute("DROP TABLE bench_customers")
