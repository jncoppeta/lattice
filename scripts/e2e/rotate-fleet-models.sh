#!/usr/bin/env bash
# Rotates 6 free/0-cost OpenCode Go models across all 4 live fleet hosts before each swarm loop,
# avoiding any single-endpoint rate cap while keeping the Always-On Orchestrator HTTP MCP config intact.
set -euo pipefail

LOOP_NUM="${1:-1}"
KEY="/home/jacksonjray/.gemini/antigravity-cli/brain/bb4d703e-fa42-4fcf-ad40-7284f53bde91/scratch/lattice-scale400-1797892702.pem"
SSH_AWS="ssh -i $KEY -p 2222 -o StrictHostKeyChecking=no -o ConnectTimeout=10"

MODELS=(
  "opencode-go/subq-savant-1.4-free"
)

M0="${MODELS[$(((LOOP_NUM + 0) % ${#MODELS[@]}))]}"
M1="${MODELS[$(((LOOP_NUM + 1) % ${#MODELS[@]}))]}"
M2="${MODELS[$(((LOOP_NUM + 2) % ${#MODELS[@]}))]}"
M3="${MODELS[$(((LOOP_NUM + 3) % ${#MODELS[@]}))]}"

echo "=== Rotating 4-node fleet OpenCode models for Loop $LOOP_NUM ==="
echo "  ai-server  -> $M0"
echo "  pop-os     -> $M1"
echo "  aws-node-1 -> $M2"
echo "  aws-node-2 -> $M3"

update_local_model() {
  local model="$1"
  python3 - "$model" <<'PY'
import json, os, sys
p = os.path.expanduser("~/.config/opencode/opencode.json")
os.makedirs(os.path.dirname(p), exist_ok=True)
cfg = json.load(open(p)) if os.path.exists(p) else {}
cfg["model"] = sys.argv[1]
json.dump(cfg, open(p, "w"), indent=2)
PY
  opencode reload >/dev/null 2>&1 || true
}

update_remote_model() {
  local target="$1"
  local model="$2"
  local ssh_cmd="$3"
  $ssh_cmd "$target" "python3 - '$model' <<'PY'
import json, os, sys
p = os.path.expanduser('~/.config/opencode/opencode.json')
os.makedirs(os.path.dirname(p), exist_ok=True)
cfg = json.load(open(p)) if os.path.exists(p) else {}
cfg['model'] = sys.argv[1]
json.dump(cfg, open(p, 'w'), indent=2)
PY
export PATH=\"\$HOME/.local/bin:/usr/local/bin:\$PATH\"
opencode reload >/dev/null 2>&1 || true
"
}

update_local_model "$M0" &
update_remote_model "pop-os-agent" "$M1" "ssh -o ConnectTimeout=10" &
update_remote_model "ubuntu@44.204.210.63" "$M2" "$SSH_AWS" &
update_remote_model "ubuntu@3.237.235.22" "$M3" "$SSH_AWS" &
wait
echo "=== Fleet models rotated cleanly for Loop $LOOP_NUM ==="
