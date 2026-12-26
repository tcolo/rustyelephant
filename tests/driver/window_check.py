#!/usr/bin/env python3
"""Window functions over the extended protocol (bound frame offsets, lag
defaults, ntile buckets), text and binary, compared between two servers:
  python3 window_check.py REF_PORT TEST_PORT"""
import sys, psycopg
def run(port):
    out=[]
    with psycopg.connect(host='127.0.0.1', port=port, user='postgres', dbname='postgres', autocommit=True) as c:
        cur=c.cursor()
        cur.execute("drop table if exists wd"); cur.execute("create table wd (a int, b text)")
        cur.execute("insert into wd values (1,'x'),(2,'y'),(3,'x'),(4,'z')")
        for q,p in [("select a, sum(a) over (order by a rows between %s preceding and current row) from wd order by a",(1,)),
                    ("select a, lag(b, %s, %s) over (order by a) from wd order by a",(2,'dflt')),
                    ("select a, ntile(%s) over (order by a) from wd order by a",(3,)),
                    ("select a, count(*) over (order by a range between %s preceding and current row) from wd order by a",(2,))]:
            try:
                cur.execute(q,p); out.append(cur.fetchall())
            except Exception as e: out.append(str(e))
            for binary in (True,):
                try:
                    cur2=c.cursor(binary=True); cur2.execute(q,p); out.append(cur2.fetchall())
                except Exception as e: out.append(str(e))
        cur.execute("drop table wd")
    return out
a,b=run(int(sys.argv[1])),run(int(sys.argv[2]))
for x,y in zip(a,b): print("same" if x==y else f"DIFF {x} | {y}")
sys.exit(a != b)
