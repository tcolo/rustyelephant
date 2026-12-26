#!/usr/bin/env python3
"""SQLAlchemy reflection of foreign keys, CHECK, UNIQUE and primary key
constraints, compared between two servers:
  python3 constraint_check.py REF_PORT TEST_PORT"""
import sys
from sqlalchemy import create_engine, inspect, text
def run(port):
    e = create_engine(f"postgresql+psycopg://postgres@127.0.0.1:{port}/postgres")
    with e.begin() as c:
        c.execute(text("drop table if exists sa_c, sa_p"))
        c.execute(text("create table sa_p (id int primary key, code text unique)"))
        c.execute(text("create table sa_c (id int primary key, pid int references sa_p on delete cascade, pcode text, constraint sa_c_code foreign key (pcode) references sa_p (code) deferrable initially deferred, check (id > 0))"))
    i = inspect(e)
    out = [i.get_foreign_keys("sa_c"), i.get_check_constraints("sa_c"), i.get_unique_constraints("sa_p"), i.get_pk_constraint("sa_c")]
    with e.begin() as c:
        c.execute(text("drop table sa_c, sa_p"))
    return out
a, b = run(int(sys.argv[1])), run(int(sys.argv[2]))
for x, y in zip(a, b):
    print("same" if x == y else f"DIFF\n {x}\n {y}")
sys.exit(a != b)
