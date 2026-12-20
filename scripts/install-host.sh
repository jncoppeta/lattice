#!/usr/bin/env bash
# Install the two Lattice systemd units (lattice.service + lattice-ui.service) and nginx vhost.
# Run as root after scripts/install.sh (Linux only; on macOS use `lattice host start` / launchd).
set -euo pipefail

if [ "$(uname -s)" = "Darwin" ]; then
  echo "install-host: macOS does not use systemd." >&2
  echo "  Start the background host directly with: lattice host start" >&2
  echo "  Or expose via Tailcat:                   lattice tailcat serve" >&2
  echo "  For automatic login startup on macOS, install a launchd LaunchAgent (~Library/LaunchAgents)." >&2
  exit 0
fi

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${HOME}/.local/bin/lattice"
if [ "${EUID:-$(id -u)}" -ne 0 ]; then
  echo "install-host: run as root (sudo $0)" >&2
  exit 1
fi

INSTALL_USER="${SUDO_USER:-jacksonjray}"
INSTALL_HOME="$(getent passwd "$INSTALL_USER" | cut -d: -f6)"
BIN="${INSTALL_HOME}/.local/bin/lattice"
if [ ! -x "$BIN" ]; then
  echo "install-host: $BIN is missing. Run scripts/install.sh as $INSTALL_USER first." >&2
  exit 1
fi

install -m 0644 "$REPO_DIR/deploy/systemd/lattice.service" /etc/systemd/system/lattice.service
install -m 0644 "$REPO_DIR/deploy/systemd/lattice-ui.service" /etc/systemd/system/lattice-ui.service
install -m 0644 "$REPO_DIR/deploy/nginx/lui.omni-project.com" /etc/nginx/sites-available/lui.omni-project.com
ln -sfn /etc/nginx/sites-available/lui.omni-project.com /etc/nginx/sites-enabled/lui.omni-project.com

systemctl daemon-reload
nginx -t

# Restart services cleanly with the installed lattice CLI and Web UI server.
systemctl stop lattice-ui.service 2>/dev/null || true
systemctl daemon-reload

systemctl enable --now lattice.service
systemctl enable --now lattice-ui.service
systemctl reload nginx

echo "install-host: lattice.service + lattice-ui.service on 127.0.0.1:3478"
