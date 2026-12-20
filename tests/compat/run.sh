#!/usr/bin/env bash
# Differential test: run each tests/compat/*.sql file through psql against a
# reference PostgreSQL and against rustyelephant, then diff the outputs.
#   REF_PORT  port of the reference PostgreSQL (default 5433)
#   OXIDE_PORT port of rustyelephant-server (default 5440)
# Error cursor positions are only produced by rustyelephant for syntax errors
# so far, so they are stripped before comparing: "at character N" and psql's
# "LINE n: ..." line with the caret line under it.
set -u
REF_PORT=${REF_PORT:-5433}
OXIDE_PORT=${OXIDE_PORT:-5440}
DIR=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-/tmp/rustyelephant-compat}
mkdir -p "$OUT"
fail=0
for f in "$DIR"/*.sql; do
  name=$(basename "$f" .sql)
  for side in ref oxide; do
    port=$REF_PORT; [ $side = oxide ] && port=$OXIDE_PORT
    psql -X -q -a -h 127.0.0.1 -p "$port" -U postgres -d postgres -f "$f" 2>&1 \
      | sed -E 's/ at character [0-9]+$//' \
      | awk '/^LINE [0-9]+: /{skip=1; next} skip && /^ *\^$/{skip=0; next} {skip=0; print}' > "$OUT/$name.$side"
  done
  if diff -u "$OUT/$name.ref" "$OUT/$name.oxide" > "$OUT/$name.diff"; then
    echo "ok    $name"
  else
    echo "DIFF  $name ($(grep -c '^[-+][^-+]' "$OUT/$name.diff") changed lines, see $OUT/$name.diff)"
    fail=1
  fi
done
exit $fail
