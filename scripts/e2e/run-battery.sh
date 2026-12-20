#!/usr/bin/env bash
set -euo pipefail

# Lattice Repeatable Full-Stack E2E Battery (CLI + Multi-Machine Fleet + Agent Browser + Bombadil)
#
# Usage:
#   ./scripts/e2e/run-battery.sh                    # Local + Agent Browser + Bombadil
#   ./scripts/e2e/run-battery.sh --with-laptop      # + pop-os-agent (laptop)
#   ./scripts/e2e/run-battery.sh --with-aws         # + 2 ephemeral AWS EC2 nodes (auto-cleaned up!)
#   ./scripts/e2e/run-battery.sh --full             # All 4 nodes (local + laptop + 2 AWS) + Agent Browser + Bombadil

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WITH_LAPTOP=0
WITH_AWS=0
KEEP_AWS=0
SKIP_BROWSER=0
SKIP_BOMBADIL=1
ALLOW_LIVE_FUZZ=0
BOMBADIL_LIMIT="${BOMBADIL_LIMIT:-25s}"
REPORT_JSON="${REPORT_JSON:-/tmp/lattice-e2e-report.json}"

for arg in "$@"; do
  case "$arg" in
    --full) WITH_LAPTOP=1; WITH_AWS=1 ;;
    --with-laptop) WITH_LAPTOP=1 ;;
    --with-aws) WITH_AWS=1 ;;
    --keep-aws) KEEP_AWS=1 ;;
    --skip-browser) SKIP_BROWSER=1 ;;
    --skip-bombadil) SKIP_BOMBADIL=1 ;;
    --with-bombadil) SKIP_BOMBADIL=0 ;;
    --allow-live-fuzz) ALLOW_LIVE_FUZZ=1; SKIP_BOMBADIL=0 ;;
    *) echo "Unknown arg: $arg" >&2; exit 2 ;;
  esac
done

if [[ "$WITH_AWS" == "1" ]] && [[ -f "$HOME/.env.aws" ]]; then
  set -a
  # shellcheck disable=SC1091
  source "$HOME/.env.aws"
  set +a
fi

PY_ARGS=(--report "$REPORT_JSON")
[[ "$WITH_LAPTOP" == "1" ]] && PY_ARGS+=(--with-laptop)
[[ "$WITH_AWS" == "1" ]] && PY_ARGS+=(--with-aws)
[[ "$KEEP_AWS" == "1" ]] && PY_ARGS+=(--keep-aws)
[[ "$SKIP_BROWSER" == "0" ]] && PY_ARGS+=(--browser-hook "$SCRIPT_DIR/browser-battery.mjs")

echo "=== [1/2] Running Lattice Fleet + Policy + Agent-Browser E2E Battery ==="
python3 "$SCRIPT_DIR/fleet-battery.py" "${PY_ARGS[@]}"

if [[ "$SKIP_BOMBADIL" == "0" ]]; then
  if command -v bombadil >/dev/null 2>&1; then
    echo "=== [2/2] Running Bombadil Autonomous UI Fuzz Campaign ($BOMBADIL_LIMIT) ==="
    TRACE_OUT="/tmp/lattice-bombadil-trace.bin"
    bombadil browser test \
      --headless \
      --no-sandbox \
      --exit-on-violation \
      --time-limit "$BOMBADIL_LIMIT" \
      --width 1280 \
      --height 800 \
      --chrome-virtual-time-policy PauseIfNetworkFetchesPending \
      --output-path "$TRACE_OUT" \
      --output-path-overwrite \
      "${LATTICE_WEB_URL:-http://127.0.0.1:3478}"
    echo "=== Bombadil campaign PASSED (0 violations, trace: $TRACE_OUT) ==="
  else
    echo "=== [2/2] Bombadil not installed — skipping autonomous UI fuzz ==="
  fi
fi

echo "=== FULL LATTICE E2E BATTERY PASSED! Report: $REPORT_JSON ==="
