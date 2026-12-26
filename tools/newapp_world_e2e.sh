#!/usr/bin/env bash
# End-to-end proof of the new-app world (docs/new-app-world.md) on THIS machine:
# a local arena-server against a disposable Postgres, in the three modes
# NEW_APP_WORLD=1, closed and 0 (tools/newapp_world_e2e.py has the checks).
#
#   tools/newapp_world_e2e.sh <postgres-port> <static-data-dir>
#
# <postgres-port>: a DISPOSABLE local server (trust auth, superuser `blades`).
# The script drops and recreates the database `newapp_e2e` on it. Never point it
# at a server whose data you need. Builds target/debug/server first.
set -euo pipefail
PORT=${1:?postgres port}; STATIC=${2:?static data dir}
cd "$(dirname "$0")/.."
DB=newapp_e2e
ADMIN="postgres://blades@127.0.0.1:$PORT/postgres"
export NB_E2E_DB_URL="postgres://blades@127.0.0.1:$PORT/$DB"
psql "$ADMIN" -qc "DROP DATABASE IF EXISTS $DB" -c "CREATE DATABASE $DB"
for d in $(ls -d migrations/*/ | sort); do
  [ -f "$d/up.sql" ] && psql "$NB_E2E_DB_URL" -q -v ON_ERROR_STOP=1 -f "$d/up.sql" >/dev/null
done
cargo build -q -p server
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
export NB_E2E_IMPORT_TOKEN="e2e-$(openssl rand -hex 8)" NB_E2E_STATE="$TMP/state.json"
export NB_E2E_BASE="http://127.0.0.1:18977"
rc=0
for mode in 1:on closed:closed 0:off; do
  flag=${mode%%:*}; phase=${mode##*:}
  NEW_APP_WORLD=$flag ARENA_DATABASE_URL="$NB_E2E_DB_URL" ARENA_IMPORT_TOKEN="$NB_E2E_IMPORT_TOKEN" \
    ARENA_UDP_PORT=27777 RUST_LOG=info target/debug/server run --host 127.0.0.1 --port 18977 \
    --static-data "$STATIC" > "$TMP/$phase.log" 2>&1 &
  pid=$!
  for _ in $(seq 1 90); do grep -q "listening on" "$TMP/$phase.log" && break; sleep 1; done
  echo "=== NEW_APP_WORLD=$flag"
  python3 -I tools/newapp_world_e2e.py "$phase" || rc=1
  kill "$pid"; wait "$pid" 2>/dev/null || true
done
exit $rc
