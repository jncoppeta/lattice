#!/usr/bin/env bash
set -uo pipefail
# Coordinated single-loop runner for Enhanced MCP 2-Loop Full-Spectrum Swarm & Seat-Lifecycle Audit:
#   1) Safe-mode Bombadil continuous UI fuzzer (bombadil-lattice-spec.ts)
#   2) Continuous Server-Error Monitor (HTTP 5xx, JSON-RPC -32603, machine flaps, Rust panics)
#   3) Enhanced MCP Full-Spectrum Swarm (Pane<->Pane, Pane->Seat, Seat->Pane, Seat->Seat,
#      scheduling, HMAC webhooks + transforms + queues + DLQ replay, real completing Bundle Runs
#      verifying inherent seat & coordinator auto-shutdown, Web UI Agents dropdown audit via agent-browser)
#   4) Post-loop SQLite /tmp* ghost-session flush + pre-warmed opencode service restart across all hosts

LOOP_NUM="${1:?usage: run-enhanced-2loop.sh <loop_num>}"
SCRATCH="/home/jacksonjray/.gemini/antigravity-cli/brain/bb4d703e-fa42-4fcf-ad40-7284f53bde91/scratch"
REPO="/home/jacksonjray/services/projects/personal/github/lattice"

STOP_BOMB="/tmp/enh2_bombadil_loop${LOOP_NUM}.stop"
STOP_SRV="/tmp/enh2_srvmon_loop${LOOP_NUM}.stop"
rm -f "$STOP_BOMB" "$STOP_SRV"
mkdir -p "$SCRATCH"

cd "$REPO"

# Start Continuous Server-Error Monitor
node scripts/e2e/server-error-monitor.mjs \
  --port 3478 \
  --min-machines 2 \
  --stop-file "$STOP_SRV" \
  --summary-out "$SCRATCH/enh2_srvmon_loop${LOOP_NUM}.json" \
  >"$SCRATCH/enh2_srvmon_loop${LOOP_NUM}.log" 2>&1 &
SRV_PID=$!

# Start Safe-Mode Continuous Bombadil UI Fuzzer Loop
node scripts/e2e/bombadil-continuous-loop.mjs \
  --url http://127.0.0.1:3478 \
  --stop-file "$STOP_BOMB" \
  --slice-secs 35 \
  --max-slices 12 \
  --out-dir "$SCRATCH/enh2_bombadil_loop${LOOP_NUM}" \
  --summary-out "$SCRATCH/enh2_bombadil_loop${LOOP_NUM}.json" \
  >"$SCRATCH/enh2_bombadil_loop${LOOP_NUM}.log" 2>&1 &
BOMB_PID=$!

# Run Enhanced MCP Full-Spectrum Swarm & Seat-Lifecycle Audit
node scripts/e2e/swarm-2loop-enhanced-mcp.mjs \
  --loop "$LOOP_NUM" \
  --opencode-per-host 16 \
  --json-out "$SCRATCH/enh2_loop${LOOP_NUM}.json"
SWARM_RC=$?

# Stop Bombadil + Server-Error Monitor cleanly
touch "$STOP_BOMB" "$STOP_SRV"
wait "$BOMB_PID" 2>/dev/null || true
wait "$SRV_PID" 2>/dev/null || true

# Flush /tmp* & worktrees/* wake-on-restart ghost sessions in opencode.db & pre-warm opencode service
FLUSH_OC_PY='import sqlite3, os
p = os.path.expanduser("~/.local/share/opencode/opencode.db")
if os.path.exists(p):
    con = sqlite3.connect(p, timeout=10)
    cur = con.cursor()
    cur.execute("UPDATE session_v2 SET time_busy=NULL, time_suspended=NULL, doorbell=0 WHERE directory LIKE \"/tmp%\" OR directory LIKE \"%/lattice/worktrees/%\"")
    cur.execute("DELETE FROM session_inbox WHERE session_id IN (SELECT id FROM session_v2 WHERE directory LIKE \"/tmp%\" OR directory LIKE \"%/lattice/worktrees/%\")")
    cur.execute("DELETE FROM job WHERE session_id IN (SELECT id FROM session_v2 WHERE directory LIKE \"/tmp%\" OR directory LIKE \"%/lattice/worktrees/%\")")
    con.commit()
    con.close()
'
node scripts/e2e/clean-fleet-state.mjs >/dev/null 2>&1 || true
(opencode service stop >/dev/null 2>&1 || true; python3 -c "$FLUSH_OC_PY" 2>/dev/null || true; opencode service start >/dev/null 2>&1 || true) &
ssh -o BatchMode=yes pop-os-agent "~/.local/bin/opencode service stop >/dev/null 2>&1 || true; python3 -c '$FLUSH_OC_PY' 2>/dev/null || true; ~/.local/bin/opencode service start >/dev/null 2>&1 || true" &
wait
sleep 1.5
node scripts/e2e/clean-fleet-state.mjs >/dev/null 2>&1 || true

echo "=== ENHANCED LOOP ${LOOP_NUM} COMBINED AUDIT SUMMARY ==="
echo "--- BOMBADIL ---"
cat "$SCRATCH/enh2_bombadil_loop${LOOP_NUM}.json" 2>/dev/null | head -n 35
echo "--- SERVER-ERROR MONITOR ---"
cat "$SCRATCH/enh2_srvmon_loop${LOOP_NUM}.json" 2>/dev/null | head -n 35

exit "$SWARM_RC"
