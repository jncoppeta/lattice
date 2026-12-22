#!/usr/bin/env bash
set -uo pipefail
# Coordinated single-loop runner:
#   1) Bombadil continuous UI fuzzer (clicking every button, link & submenu on http://127.0.0.1:3478)
#   2) 4-Host + Web UI Server-Error Monitor (journalctl + 2s HTTP 5xx / JSON-RPC -32603 / machine-flap probes + remote panic scan)
#   3) 84-Agent 4-Node Enterprise Swarm (21 real AI agents/node, 16 ws x 48 tabs, 4 live orchestrators, dedicated aws-node-2 code review, APIs/webhooks/transforms/queues/DAGs/wishlist)

LOOP_NUM="${1:?usage: run-ent5-loop.sh <loop_num> [soak_secs]}"
SOAK_SECS="${2:-0}"
SCRATCH="/home/jacksonjray/.gemini/antigravity-cli/brain/bb4d703e-fa42-4fcf-ad40-7284f53bde91/scratch"
AWS_KEY="$SCRATCH/lattice-ent5-1797909933.pem"
REPO="/home/jacksonjray/services/projects/personal/github/lattice"

STOP_BOMB="/tmp/ent5_bombadil_loop${LOOP_NUM}.stop"
STOP_SRV="/tmp/ent5_srvmon_loop${LOOP_NUM}.stop"
rm -f "$STOP_BOMB" "$STOP_SRV"

cd "$REPO"

# Start Continuous 4-Host + Web UI Server-Error Monitor
node scripts/e2e/server-error-monitor.mjs \
  --port 3478 \
  --stop-file "$STOP_SRV" \
  --aws-key "$AWS_KEY" \
  --summary-out "$SCRATCH/ent5_srvmon_loop${LOOP_NUM}.json" \
  >"$SCRATCH/ent5_srvmon_loop${LOOP_NUM}.log" 2>&1 &
SRV_PID=$!

# Start Continuous Bombadil UI Fuzzer Loop (clicking every button, link & submenu throughout the entire swarm loop!)
node scripts/e2e/bombadil-continuous-loop.mjs \
  --url http://127.0.0.1:3478 \
  --stop-file "$STOP_BOMB" \
  --slice-secs 40 \
  --max-slices 15 \
  --out-dir "$SCRATCH/bombadil_loop${LOOP_NUM}" \
  --summary-out "$SCRATCH/ent5_bombadil_loop${LOOP_NUM}.json" \
  >"$SCRATCH/ent5_bombadil_loop${LOOP_NUM}.log" 2>&1 &
BOMB_PID=$!

# Run the 84-Agent 4-Node Enterprise Swarm
SWARM_ARGS=(
  --loop "$LOOP_NUM"
  --opencode-per-host 17
  --hold-secs 12
  --json-out "$SCRATCH/ent5_loop${LOOP_NUM}.json"
  --wishlist-out "$SCRATCH/ent5_wishlist_loop${LOOP_NUM}.json"
)
if [ "$SOAK_SECS" -gt 0 ]; then
  SWARM_ARGS+=(--soak-secs "$SOAK_SECS")
fi

node scripts/e2e/enterprise-80agent-4node-swarm.mjs "${SWARM_ARGS[@]}"
SWARM_RC=$?

# Stop Bombadil + Server-Error Monitor cleanly and wait for their JSON summaries
touch "$STOP_BOMB" "$STOP_SRV"
wait "$BOMB_PID" 2>/dev/null || true
wait "$SRV_PID" 2>/dev/null || true

# Post-loop fleet cleanup + flush ALL opencode background services AND clear /tmp* wake-on-restart swarm sessions
# so ZERO ghost sessions from a closed loop ever resume into the next loop (never touching real user sessions)!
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
ssh -i "$AWS_KEY" -p 2222 -o BatchMode=yes -o StrictHostKeyChecking=no ubuntu@100.53.224.80 "~/.local/bin/opencode service stop >/dev/null 2>&1 || true; python3 -c '$FLUSH_OC_PY' 2>/dev/null || true; ~/.local/bin/opencode service start >/dev/null 2>&1 || true" &
ssh -i "$AWS_KEY" -p 2222 -o BatchMode=yes -o StrictHostKeyChecking=no ubuntu@3.238.107.12 "~/.local/bin/opencode service stop >/dev/null 2>&1 || true; python3 -c '$FLUSH_OC_PY' 2>/dev/null || true; ~/.local/bin/opencode service start >/dev/null 2>&1 || true" &
wait
sleep 1.5
node scripts/e2e/clean-fleet-state.mjs >/dev/null 2>&1 || true

echo "=== LOOP ${LOOP_NUM} COMBINED AUDIT SUMMARY ==="
echo "--- BOMBADIL CONTINUOUS FUZZER ---"
cat "$SCRATCH/ent5_bombadil_loop${LOOP_NUM}.json" 2>/dev/null | head -n 45
echo "--- SERVER-ERROR MONITOR ---"
cat "$SCRATCH/ent5_srvmon_loop${LOOP_NUM}.json" 2>/dev/null | head -n 45

exit "$SWARM_RC"
