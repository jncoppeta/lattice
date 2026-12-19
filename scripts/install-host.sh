#!/usr/bin/env bash
# Install systemd units and the lui nginx vhost for this machine.
# Run as root after scripts/install.sh. Stops the old latticed / lattice-web split.
set -euo pipefail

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

# Old split: separate latticed binary, Node UI on 7330, Rust lattice-web on 7327.
systemctl stop latticed.service 2>/dev/null || true
systemctl disable latticed.service 2>/dev/null || true
rm -f /etc/systemd/system/latticed.service
rm -f /etc/systemd/system/multi-user.target.wants/latticed.service
systemctl stop lattice-ui.service 2>/dev/null || true
systemctl daemon-reload

if command -v docker >/dev/null && docker ps -aq -f name=lattice-web | grep -q .; then
  docker stop lattice-web >/dev/null 2>&1 || true
  docker rm lattice-web >/dev/null 2>&1 || true
fi

systemctl enable --now lattice.service
systemctl enable --now lattice-ui.service
systemctl reload nginx

OLD_BIN="${INSTALL_HOME}/.local/bin/latticed"
if [ -e "$OLD_BIN" ] || [ -L "$OLD_BIN" ]; then
  ln -sfn "$BIN" "$OLD_BIN"
  echo "install-host: $OLD_BIN -> $BIN (old scripts keep working)"
fi

echo "install-host: lattice.service + lattice-ui.service on 127.0.0.1:3478"
