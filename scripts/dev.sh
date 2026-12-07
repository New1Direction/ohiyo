#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

find_bun() {
  if [[ -n "${BUN:-}" && -x "$BUN" ]]; then
    echo "$BUN"
    return 0
  fi
  if command -v bun >/dev/null 2>&1; then
    echo "$(command -v bun)"
    return 0
  fi
  return 1
}

BUN_BIN="$(find_bun || true)"
if [[ -z "$BUN_BIN" ]]; then
  echo "error: bun 1.4+ is required. Install from https://bun.sh or set BUN=/path/to/bun" >&2
  exit 1
fi

for cmd in cargo node openssl; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: $cmd is required on PATH" >&2
    exit 1
  fi
done

ENV_FILE="$ROOT/server/.env"
if [[ ! -f "$ENV_FILE" ]]; then
  cp "$ROOT/server/.env.example" "$ENV_FILE"
  SECRET="$(openssl rand -base64 48 | tr -d '\n')"
  if grep -q '^JWT_SECRET=' "$ENV_FILE"; then
    awk -v s="$SECRET" '/^JWT_SECRET=/ { print "JWT_SECRET=" s; next } { print }' "$ENV_FILE" > "$ENV_FILE.tmp"
    mv "$ENV_FILE.tmp" "$ENV_FILE"
  else
    printf '\nJWT_SECRET=%s\n' "$SECRET" >> "$ENV_FILE"
  fi
  echo "Created $ENV_FILE with a generated JWT_SECRET."
fi

if [[ ! -d "$ROOT/client/node_modules" ]]; then
  echo "Installing client dependencies..."
  (cd "$ROOT/client" && "$BUN_BIN" install --frozen-lockfile)
fi

SERVER_PID=""
CLIENT_PID=""
cleanup() {
  local code=$?
  trap - EXIT INT TERM
  if [[ -n "$CLIENT_PID" ]]; then kill "$CLIENT_PID" 2>/dev/null || true; fi
  if [[ -n "$SERVER_PID" ]]; then kill "$SERVER_PID" 2>/dev/null || true; fi
  wait 2>/dev/null || true
  exit "$code"
}
trap cleanup EXIT INT TERM

echo "Starting Ohiyo server on http://localhost:3000 ..."
(cd "$ROOT/server" && exec cargo run --locked) &
SERVER_PID=$!

echo "Starting Ohiyo client on http://localhost:1420 ..."
(cd "$ROOT/client" && exec "$BUN_BIN" run dev) &
CLIENT_PID=$!

wait
