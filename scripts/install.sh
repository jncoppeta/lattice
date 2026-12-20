#!/usr/bin/env bash
# Install the bundled Lattice binary.
#
# `lattice` is the CLI, the TUI, and the daemon (`lattice daemon`), plus the
# Tailcat engine and the host API remote Web UIs connect to (ADR-0022). This
# installs that one file. The other Lattice component is the Web UI (web/).
#
# Usage: scripts/install.sh [--debug] [--prefix DIR]   (default DIR: ~/.local/bin)
# Build needs: cargo, go (Tailcat engine), bun (embedded host API).
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${HOME}/.local/bin"
PROFILE="release"

while [ $# -gt 0 ]; do
  case "$1" in
    --debug) PROFILE="debug" ;;
    --prefix) PREFIX="$2"; shift ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

for tool in cargo go; do
  command -v "$tool" >/dev/null || { echo "install: '$tool' is required to build lattice" >&2; exit 1; }
done
if ! command -v bun >/dev/null \
  && [ ! -x "${HOME}/.bun/bin/bun" ] \
  && [ ! -x "/opt/homebrew/bin/bun" ] \
  && [ ! -x "/usr/local/bin/bun" ] \
  && [ -z "${LATTICE_HOST_BIN:-}" ]; then
  echo "install: 'bun' is required to embed the host API (https://bun.sh)." >&2
  echo "         Without it, remote Web UIs cannot connect to this computer." >&2
  exit 1
fi

cd "$REPO_DIR"
if [ "$PROFILE" = "release" ]; then
  cargo build --release -p lattice
else
  cargo build -p lattice
fi

mkdir -p "$PREFIX"
install -m 0755 "target/${PROFILE}/lattice" "${PREFIX}/lattice.new"
mv -f "${PREFIX}/lattice.new" "${PREFIX}/lattice"

echo "Installed ${PREFIX}/lattice."
if [ "$(uname -s)" = "Darwin" ]; then
  echo "macOS background host: run 'lattice host start' (or configure a launchd LaunchAgent)."
else
  echo "This machine's systemd units: sudo scripts/install-host.sh"
fi
case ":${PATH}:" in
  *":${PREFIX}:"*) ;;
  *) echo "Add ${PREFIX} to your PATH." ;;
esac
echo "Make this computer reachable from a Lattice Web UI anywhere: lattice tailcat serve"
