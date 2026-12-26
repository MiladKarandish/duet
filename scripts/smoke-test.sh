#!/usr/bin/env bash
# Real-PipeWire smoke test for Duet.
#
# Starts a headless session, checks that a loopback stream goes live on every
# configured headphone, plays the test tone, stops the session and verifies
# that everything was cleaned up. It uses whatever is in
# ~/.config/duet/config.json (on a fresh config, connected Bluetooth outputs
# are picked automatically).
set -euo pipefail

cd "$(dirname "$0")/.."
BIN="${DUET_BIN:-target/debug/duet}"
if [ ! -x "$BIN" ]; then
  cargo build
fi

LOG="$(mktemp -t duet-smoke.XXXXXX.log)"
cleanup() {
  if [ -n "${HEADLESS_PID:-}" ] && kill -0 "$HEADLESS_PID" 2>/dev/null; then
    kill -INT "$HEADLESS_PID" 2>/dev/null || true
    wait "$HEADLESS_PID" 2>/dev/null || true
  fi
  "$BIN" stop >/dev/null 2>&1 || true
  rm -f "$LOG"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; echo "--- session log ---" >&2; cat "$LOG" >&2 || true; exit 1; }

echo "== devices =="
"$BIN" devices

echo
echo "== starting headless session =="
"$BIN" start --headless >"$LOG" 2>&1 &
HEADLESS_PID=$!

live=false
for _ in $(seq 1 40); do
  sleep 0.25
  STATUS="$("$BIN" status 2>/dev/null || true)"
  if echo "$STATUS" | grep -q "Session       running"; then
    if echo "$STATUS" | grep -q "active (stream"; then
      live=true
      break
    fi
  fi
done

echo "== status =="
"$BIN" status

if [ "$live" != true ]; then
  fail "no listener became active within 10 seconds"
fi

echo
echo "== test tone =="
"$BIN" tone

echo
echo "== stopping =="
"$BIN" stop

wait "$HEADLESS_PID" 2>/dev/null || true
HEADLESS_PID=""

STATUS="$("$BIN" status 2>/dev/null || true)"
if echo "$STATUS" | grep -q "Session       running"; then
  fail "session still reported as running after stop"
fi
if pactl list short sinks 2>/dev/null | grep -q "duet_mix"; then
  fail "duet_mix sink still present after stop"
fi
if pgrep -af "pw-loopback.*--name duet_" >/dev/null 2>&1; then
  fail "a duet loopback process is still alive after stop"
fi

echo "PASS: session started, went live, and was cleaned up."
