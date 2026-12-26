#!/usr/bin/env bash
# Dump/restore round trip. tests/dump/schema.sql is built in a reference
# PostgreSQL and dumped with pg_dump; the dump is restored into a fresh
# rustyelephant, which is dumped again in every format (plain, custom with
# pg_restore, directory with parallel workers, INSERTs, schema and data
# separately), each dump restored into another fresh rustyelephant and
# dumped as plain SQL. The plain dump is also restored back into
# PostgreSQL. Every resulting dump must equal PostgreSQL's own. So does
# pg_dumpall's of the roles.
#   REF_PORT    reference PostgreSQL (default 5433)
#   OXIDE_BIN   the server binary (default target/release/rustyelephant-server)
#   OXIDE_PORT  port for the fresh servers (default 5443)
set -u
REF_PORT=${REF_PORT:-5433}
OXIDE_PORT=${OXIDE_PORT:-5443}
DIR=$(cd "$(dirname "$0")" && pwd)
BIN=${OXIDE_BIN:-$DIR/../../target/release/rustyelephant-server}
OUT=${OUT:-/tmp/rustyelephant-dump}
rm -rf "$OUT"; mkdir -p "$OUT"
R="psql -X -q -v ON_ERROR_STOP=1 -h 127.0.0.1 -p $REF_PORT -U postgres"
O="-h 127.0.0.1 -p $OXIDE_PORT -U postgres"
$R -d postgres -c "SET client_min_messages = warning" -c "DROP DATABASE IF EXISTS re_dump_src" -c "DROP DATABASE IF EXISTS re_dump_back" \
   -c "CREATE DATABASE re_dump_src" -c "CREATE DATABASE re_dump_back" >/dev/null
NAMES='regress_dump_a, regress_dump_b, "regress Dump c"'
$R -d postgres -c "SET client_min_messages = warning" -c "DROP ROLE IF EXISTS $NAMES" -f "$DIR/roles.sql" >/dev/null
$R -d re_dump_src -f "$DIR/schema.sql" >/dev/null
pg_dumpall --roles-only -h 127.0.0.1 -p $REF_PORT -U postgres > "$OUT/roles.sql"
pg_dump -h 127.0.0.1 -p $REF_PORT -U postgres re_dump_src > "$OUT/ref.sql"

errs() { if [ -s "$2" ]; then echo "$1 printed:"; cat "$2"; fail=1; fi; }
fail=0
serve() {
  (nohup "$BIN" -p $OXIDE_PORT -D "$OUT/$1" > "$OUT/$1.log" 2>&1 &)
  for _ in $(seq 300); do pg_isready -q $O && return 0; sleep 0.1; done
  echo "the server does not start:"; cat "$OUT/$1.log"; exit 1
}
start() {
  rm -rf "$OUT/$1"; serve "$1"
  # (the one error that PostgreSQL gives too)
  psql -X -q $O -d postgres -f "$OUT/roles.sql" 2>&1 >/dev/null | grep -v 'role "postgres" already exists' > "$OUT/$1.roles.err"
  errs "restore of the roles" "$OUT/$1.roles.err"
}
# (until it has written its checkpoint and the port is free)
stop() {
  pkill -f "rustyelephant-server -p $OXIDE_PORT"
  for _ in $(seq 300); do pgrep -f "rustyelephant-server -p $OXIDE_PORT" >/dev/null || return 0; sleep 0.1; done
  echo "the server does not stop"; exit 1
}

# PostgreSQL's dump into rustyelephant, and rustyelephant's dumps of it
stop; start data
psql -X -q $O -d postgres -f "$OUT/ref.sql" > /dev/null 2> "$OUT/restore.err"
pg_dump $O postgres > "$OUT/plain.sql" 2> "$OUT/dump.err"
pg_dump -Fc $O postgres > "$OUT/custom.dump" 2>> "$OUT/dump.err"
pg_dump -Fd -j 2 -f "$OUT/dir.dump" $O postgres 2>> "$OUT/dump.err"
pg_dump --inserts $O postgres > "$OUT/inserts.sql" 2>> "$OUT/dump.err"
pg_dump --column-inserts --rows-per-insert=2 $O postgres > "$OUT/colinserts.sql" 2>> "$OUT/dump.err"
pg_dump -s $O postgres > "$OUT/schema-only.sql" 2>> "$OUT/dump.err"
pg_dump -a --disable-triggers $O postgres > "$OUT/data-only.sql" 2>> "$OUT/dump.err"
# the same after a restart
stop; serve data
pg_dump $O postgres > "$OUT/restarted.sql" 2>> "$OUT/dump.err"
pg_dumpall --roles-only $O > "$OUT/our-roles.sql" 2>> "$OUT/dump.err"
stop
errs "restore of PostgreSQL's dump" "$OUT/restore.err"
errs "pg_dump" "$OUT/dump.err"

# each format restored into a fresh server
for f in custom dir inserts colinserts split; do
  start "r-$f"
  case $f in
    custom) pg_restore $O -d postgres "$OUT/custom.dump" 2> "$OUT/r-$f.err" ;;
    dir) pg_restore -j 2 $O -d postgres "$OUT/dir.dump" 2> "$OUT/r-$f.err" ;;
    # --disable-triggers enables all of them at the end: back to what they
    # were. Neither dump refreshes the materialized views
    split) { psql -X -q $O -d postgres -f "$OUT/schema-only.sql" && psql -X -q $O -d postgres -f "$OUT/data-only.sql" &&
      psql -X -q $O -d postgres -c "ALTER TABLE watched DISABLE TRIGGER g_off, ENABLE REPLICA TRIGGER h_replica, ENABLE ALWAYS TRIGGER i_always" &&
      psql -X -q $O -d postgres -f <(grep '^REFRESH' "$OUT/ref.sql"); } > /dev/null 2> "$OUT/r-$f.err" ;;
    *) psql -X -q $O -d postgres -f "$OUT/$f.sql" > /dev/null 2> "$OUT/r-$f.err" ;;
  esac
  pg_dump $O postgres > "$OUT/r-$f.sql" 2>> "$OUT/r-$f.err"
  stop
  errs "restore of the $f dump" "$OUT/r-$f.err"
done

# and back: rustyelephant's dump restores into PostgreSQL as the original
$R -d re_dump_back -f "$OUT/plain.sql" > /dev/null 2> "$OUT/back.err"
pg_dump -h 127.0.0.1 -p $REF_PORT -U postgres re_dump_back > "$OUT/back.sql"
errs "restore into PostgreSQL" "$OUT/back.err"

# what may differ: the server version line and the \restrict keys
norm() { sed -E -e '/^\\(un)?restrict /d' -e 's/^(-- Dumped from database version 19\.0).*/\1/' "$1"; }
for f in plain restarted r-custom r-dir r-inserts r-colinserts r-split back; do
  if diff -u <(norm "$OUT/ref.sql") <(norm "$OUT/$f.sql") > "$OUT/$f.diff"; then
    echo "ok    $f"
  else
    echo "DIFF  $f (see $OUT/$f.diff)"; fail=1
  fi
done
if diff -u <(norm "$OUT/roles.sql") <(norm "$OUT/our-roles.sql") > "$OUT/our-roles.diff"; then echo "ok    roles"; else echo "DIFF  roles (see $OUT/our-roles.diff)"; fail=1; fi
$R -d postgres -c "DROP DATABASE re_dump_src" -c "DROP DATABASE re_dump_back" -c "DROP ROLE $NAMES" >/dev/null
exit $fail
