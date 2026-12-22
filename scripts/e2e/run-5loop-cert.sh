#!/usr/bin/env bash
# Runs the full 5-consecutive-loop ZERO-CODE-CHANGE Hyper-Scale 4-Node Certification Campaign
# across ai-server, pop-os, aws-node-1 (44.204.210.63), and aws-node-2 (3.237.235.22).
set -euo pipefail

REPO="/home/jacksonjray/services/projects/personal/github/lattice"
ART="/home/jacksonjray/.gemini/antigravity-cli/brain/bb4d703e-fa42-4fcf-ad40-7284f53bde91"
SCRATCH="$ART/scratch"
mkdir -p "$SCRATCH"
KEY="$SCRATCH/lattice-scale400-1797892702.pem"
SSH_AWS="ssh -i $KEY -p 2222 -o StrictHostKeyChecking=no -o ConnectTimeout=10"
AWS1_IP="44.204.210.63"
AWS2_IP="3.237.235.22"

wait_all_4() {
  for i in $(seq 1 25); do
    OUT=$(curl -s http://127.0.0.1:3478/api/machines | node -e '
      const d = JSON.parse(require("fs").readFileSync(0,"utf8"));
      const all = [d.local, ...(d.machines||[])].filter(Boolean);
      console.log(all.map(m => `${m.name}(${m.id}):${m.status}:daemon=${m.daemon_ok}:${m.latency_ms}ms`).join(" | "));
      process.exit(all.length === 4 && all.every(m => m.status === "connected" && m.daemon_ok) ? 0 : 1);
    ') && { echo "ALL_4_CONNECTED: $OUT"; return 0; }
    echo "  wait $i: $OUT"
    sleep 2
  done
  echo "ERROR: Not all 4 machines connected!"
  return 1
}

clean_all_4() {
  node "$REPO/scripts/e2e/clean-fleet-state.mjs" 3478
}

START_LOOP="${1:-1}"
END_LOOP="${2:-5}"

for L in $(seq "$START_LOOP" "$END_LOOP"); do
  echo ""
  echo "=================================================================="
  echo "  HYPER-SCALE 4-NODE CERTIFICATION — LOOP $L / 5 (ZERO CODE CHANGES)"
  echo "=================================================================="
  wait_all_4
  clean_all_4
  "$REPO/scripts/e2e/rotate-fleet-models.sh" "$L"

  if [ "$L" = "1" ]; then
    echo "=== Loop 1: Starting LIVE agent-browser recording ==="
    agent-browser --session scale400-ui open http://127.0.0.1:3478 >/dev/null 2>&1 || true
    agent-browser --session scale400-ui set viewport 1440 900 >/dev/null 2>&1 || true
    agent-browser --session scale400-ui record start "$ART/cert5_hyper_loop1.webm" >/dev/null 2>&1 || true
    (
      sleep 30
      agent-browser --session scale400-ui screenshot "$ART/cert5_hyper_loop1_mid.png" >/dev/null 2>&1 || true
      sleep 35
      agent-browser --session scale400-ui screenshot "$ART/cert5_hyper_loop1_late.png" >/dev/null 2>&1 || true
    ) &
    MON_PID=$!
    node "$REPO/scripts/e2e/massive-4node-live-swarm.mjs" \
      --loop 1 --workspaces-per-host 3 --opencode-per-host 6 --xfer-mib 8 --hold-secs 8 \
      --json-out "$SCRATCH/cert_loop1.json"
    wait $MON_PID 2>/dev/null || true
    agent-browser --session scale400-ui record stop >/dev/null 2>&1 || true
    echo "Loop 1 browser errors: $(agent-browser --session scale400-ui errors 2>&1 || echo NONE)"
  elif [ "$L" = "2" ]; then
    node "$REPO/scripts/e2e/massive-4node-live-swarm.mjs" \
      --loop 2 --workspaces-per-host 3 --opencode-per-host 6 --xfer-mib 8 --hold-secs 6 \
      --json-out "$SCRATCH/cert_loop2.json"
    echo "=== Loop 2 Chaos A: Live AWS iptables UDP DROP -> DERP failover -> restore ==="
    $SSH_AWS ubuntu@$AWS1_IP 'sudo iptables -I INPUT 1 -p udp --dport 1024:65535 -j DROP'
    sleep 3
    FAILS=0
    for k in $(seq 1 10); do
      R=$(curl -s -m 12 -X POST http://127.0.0.1:3478/api/machines/tc2/api/rpc \
        -H 'Content-Type: application/json' \
        -d '{"jsonrpc":"2.0","id":1,"method":"session.pane.list","params":{}}')
      echo "$R" | grep -q '"result"' || FAILS=$((FAILS + 1))
      sleep 0.5
    done
    $SSH_AWS ubuntu@$AWS1_IP 'sudo iptables -D INPUT -p udp --dport 1024:65535 -j DROP'
    echo "[$([ "$FAILS" -eq 0 ] && echo PASS || echo FAIL)] L2-DERP-FAILOVER aws-node-1 UDP DROP RPC fails=$FAILS/10"
    [ "$FAILS" -eq 0 ]
    echo "=== Loop 2 Chaos B: 400-Agent Scale + 50k Msgs + 600 Slowloris + SIGKILL + Bidirectional Reply ==="
    node "$REPO/scripts/e2e/scale400-chaos-suite.mjs" --mode local --json-out "$SCRATCH/cert_loop2_scale400.json"
  elif [ "$L" = "3" ]; then
    node "$REPO/scripts/e2e/massive-4node-live-swarm.mjs" \
      --loop 3 --workspaces-per-host 3 --opencode-per-host 6 --xfer-mib 8 --hold-secs 6 \
      --json-out "$SCRATCH/cert_loop3.json"
    echo "=== Loop 3 Enterprise Matrix: 4 Configs (default, mtls-required, aged-db, rbac-tight) ==="
    node "$REPO/scripts/e2e/enterprise-16agent-mesh-suite.mjs" --all-configs --json-out "$SCRATCH/cert_loop3_enterprise.json"
    echo "=== Loop 3 Live Cross-Host RBAC Anti-Exfiltration on aws-node-1 ==="
    $SSH_AWS ubuntu@$AWS1_IP '~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set files_upload off && ~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set files_download off && ~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set messaging_expose off'
    sleep 1
    UP_CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST 'http://127.0.0.1:3478/api/machines/tc2/api/fs/upload/raw?dir=/tmp&name=rbac-blocked.bin' --data-binary 'blocked')
    DL_CODE=$(curl -s -o /dev/null -w '%{http_code}' 'http://127.0.0.1:3478/api/machines/tc2/api/fs/download?path=/etc/hostname')
    MSG_RES=$(curl -s -X POST http://127.0.0.1:3478/api/machines/tc2/api/rpc -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"msg.send","params":{"to_target":"shell","text":"blocked"}}')
    $SSH_AWS ubuntu@$AWS1_IP '~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set files_upload on && ~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set files_download on && ~/.local/bin/lattice --runtime-dir /tmp/lattice-run policy set messaging_expose on'
    sleep 1
    DL_OK=$(curl -s -o /dev/null -w '%{http_code}' 'http://127.0.0.1:3478/api/machines/tc2/api/fs/download?path=/etc/hostname')
    echo "L3-LIVE-RBAC: blocked(up=$UP_CODE, dl=$DL_CODE, msg_err=$(echo "$MSG_RES" | grep -c 'error')), restored(dl=$DL_OK)"
    [ "$UP_CODE" = "403" ] && [ "$DL_CODE" = "403" ] && echo "$MSG_RES" | grep -q 'error' && [ "$DL_OK" = "200" ]
  elif [ "$L" = "4" ]; then
    echo "=== Loop 4: WireGuard Rekey Soak (190s) + Live Slow 4G agent-browser Recording ==="
    agent-browser --session scale400-ui open http://127.0.0.1:3478 >/dev/null 2>&1 || true
    agent-browser --session scale400-ui set viewport 1440 900 >/dev/null 2>&1 || true
    agent-browser --session scale400-ui record start "$ART/cert5_hyper_loop4_slow4g.webm" >/dev/null 2>&1 || true
    (
      sleep 35
      agent-browser --session scale400-ui screenshot "$ART/cert5_hyper_loop4_soak.png" >/dev/null 2>&1 || true
    ) &
    MON4_PID=$!
    node "$REPO/scripts/e2e/massive-4node-live-swarm.mjs" \
      --loop 4 --workspaces-per-host 3 --opencode-per-host 6 --xfer-mib 8 --hold-secs 6 --soak-secs 190 \
      --json-out "$SCRATCH/cert_loop4.json"
    wait $MON4_PID 2>/dev/null || true
    agent-browser --session scale400-ui record stop >/dev/null 2>&1 || true
    echo "Loop 4 browser errors: $(agent-browser --session scale400-ui errors 2>&1 || echo NONE)"
  elif [ "$L" = "5" ]; then
    node "$REPO/scripts/e2e/massive-4node-live-swarm.mjs" \
      --loop 5 --workspaces-per-host 3 --opencode-per-host 6 --xfer-mib 8 --hold-secs 6 \
      --json-out "$SCRATCH/cert_loop5.json"
    echo "=== Loop 5 Full SLA & Gaps Regression Verification ==="
    if [ -f "$REPO/scripts/e2e/all-agent-features-sla.mjs" ]; then
      node "$REPO/scripts/e2e/all-agent-features-sla.mjs" --json-out "$SCRATCH/cert_loop5_sla.json"
    fi
    if [ -f "$REPO/scripts/e2e/gaps-verification-suite.mjs" ]; then
      node "$REPO/scripts/e2e/gaps-verification-suite.mjs" --json-out "$SCRATCH/cert_loop5_gaps.json"
    fi
  fi

  clean_all_4
  echo ">>> LOOP $L / 5 PASSED CLEANLY!"
done

echo ""
echo "=================================================================="
echo "  ALL REQUESTED HYPER-SCALE CERTIFICATION LOOPS PASSED!"
echo "=================================================================="
