#!/usr/bin/env python3
"""Write what pg_settings says about each parameter, whatever its value
(guc_parameters.dat), and the other rows that never change: wait events and
the tables of the information schema.

usage: python3 -I tools/gen_settings.py PG_SOURCE PORT crates/rustyelephant-core/src/pgcat/rows
"""
import re, subprocess, sys

src, port, out = sys.argv[1:4]
dat = open(src + "/src/backend/utils/misc/guc_parameters.dat").read()
secret = [m[1] for m in re.finditer(r"\{ name => '(\w+)'.*?\n\}", dat, re.S) if "GUC_SUPERUSER_ONLY" in m[0]]

def rows(q):
    return subprocess.run(["psql", "-X", "-h", "localhost", "-p", port, "-U", "postgres", "-Atc", f"copy ({q}) to stdout", "postgres"], check=True, capture_output=True, text=True).stdout

names = ",".join(f"'{s}'" for s in secret)
open(f"{out}/pg_settings.tsv", "w").write(rows(f"""select name, unit, category, short_desc, extra_desc, context, vartype, min_val, max_val, enumvals, boot_val,
  pg_settings_get_flags(name) || case when name in ({names}) then '{{SUPERUSER_ONLY}}'::text[] else '{{}}' end from pg_settings"""))
open(f"{out}/pg_wait_events.tsv", "w").write(rows("select type, name, description from pg_wait_events"))
for t in ["sql_features", "sql_implementation_info", "sql_parts", "sql_sizing"]:
    open(f"{out}/{t}.tsv", "w").write(rows(f"select * from information_schema.{t}"))
