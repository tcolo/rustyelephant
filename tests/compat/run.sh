#!/usr/bin/env bash
# Differential test: run each tests/compat/*.sql file through psql against a
# reference PostgreSQL and against rustyelephant, then diff the outputs.
#   REF_PORT  port of the reference PostgreSQL (default 5433)
#   OXIDE_PORT port of rustyelephant-server (default 5440)
# Outputs are compared byte for byte, error cursors included ("at character
# N" and psql's LINE/caret lines). LOOSE=1 strips the cursors first.
set -u
REF_PORT=${REF_PORT:-5433}
OXIDE_PORT=${OXIDE_PORT:-5440}
DIR=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-/tmp/rustyelephant-compat}
mkdir -p "$OUT"
fail=0
# (subscriptions.sql is the last one: PostgreSQL keeps the replication slot
# pg_conflict_detection for minutes, which holds dead rows and is counted)
for f in $(ls "$DIR"/*.sql | grep -v /subscriptions.sql) "$DIR"/subscriptions.sql; do
  [ -f "$f" ] || continue
  name=$(basename "$f" .sql)
  # (which locales there are, like C.UTF-8 and en_US, is up to the system;
  # rustyelephant has those of Linux everywhere)
  [ "$name" = collations ] && [ "$(uname)" != Linux ] && continue
  for side in ref oxide; do
    port=$REF_PORT; [ $side = oxide ] && port=$OXIDE_PORT
    if [ "${LOOSE:-0}" = 1 ]; then
      psql -X -q -a -h 127.0.0.1 -p "$port" -U postgres -d postgres -f "$f" 2>&1 \
        | sed -E 's/ at character [0-9]+$//' \
        | awk '/^LINE [0-9]+: /{skip=1; next} skip && /^ *\^$/{skip=0; next} {skip=0; print}' > "$OUT/$name.$side"
    else
      psql -X -q -a -h 127.0.0.1 -p "$port" -U postgres -d postgres -f "$f" > "$OUT/$name.$side" 2>&1
    fi
  done
  # psql gives a notice the number of the line it reads when the notice
  # arrives: during COPY's data, any of them
  if [ "$name" = trigger_views_and_keys ]; then
    for side in ref oxide; do sed -E 's/^(psql:.*:)[0-9]+(: NOTICE:)/\1\2/' "$OUT/$name.$side" > "$OUT/tmp" && mv "$OUT/tmp" "$OUT/$name.$side"; done
  fi
  [ "$(uname)" = Linux ] || "${PYTHON:-python3}" "$DIR/platforms.py" "$name" "$OUT/$name.ref" "$OUT/$name.oxide"
  if diff -u "$OUT/$name.ref" "$OUT/$name.oxide" > "$OUT/$name.diff"; then
    echo "ok    $name"
  else
    echo "DIFF  $name ($(grep -c '^[-+][^-+]' "$OUT/$name.diff") changed lines, see $OUT/$name.diff)"
    fail=1
  fi
done
exit $fail
