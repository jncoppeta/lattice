#!/usr/bin/env bash
set -euo pipefail

# Build, verify, tag, and publish a versioned Lattice CLI binary to the PRIVATE
# GitHub repository (github.com/jncoppeta/lattice). Never modifies repo visibility.
#
# Usage:
#   ./scripts/release.sh              # publishes current Cargo.toml workspace version (e.g. 0.1.0)
#   ./scripts/release.sh 0.1.1        # bumps Cargo.toml version to 0.1.1, tests, builds, tags, publishes
#   ./scripts/release.sh --no-push    # build & package dist/ locally without tagging/uploading

REPO="jncoppeta/lattice"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

NO_PUSH=0
REQUESTED_VER=""
for arg in "$@"; do
  case "$arg" in
    --no-push) NO_PUSH=1 ;;
    -h|--help)
      sed -n '3,11p' "$0"
      exit 0
      ;;
    *) REQUESTED_VER="${arg#v}" ;;
  esac
done

CURRENT_VER="$(awk -F'"' '/^\[workspace\.package\]/{f=1} f && /^version =/{print $2; exit}' Cargo.toml)"
VERSION="${REQUESTED_VER:-$CURRENT_VER}"
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "error: invalid SemVer version '$VERSION'" >&2
  exit 1
fi
TAG="v${VERSION}"

# Safety gate: strictly confirm repository remains PRIVATE before touching GitHub
if [[ "$NO_PUSH" -eq 0 ]]; then
  IS_PRIVATE="$(gh repo view "$REPO" --json isPrivate --jq '.isPrivate' 2>/dev/null || echo "false")"
  if [[ "$IS_PRIVATE" != "true" ]]; then
    echo "error: refusing to publish because $REPO is not confirmed private (isPrivate=$IS_PRIVATE)" >&2
    exit 1
  fi
fi

# Bump workspace version in Cargo.toml AND Web UI web/package.json (+ package-lock.json)
WEB_VER="$(node -e "console.log(JSON.parse(require('fs').readFileSync('web/package.json','utf8')).version)" 2>/dev/null || echo "")"
if [[ "$VERSION" != "$CURRENT_VER" || "$VERSION" != "$WEB_VER" ]]; then
  echo "==> Syncing CLI & Web UI versions -> $VERSION (was CLI=$CURRENT_VER, Web=$WEB_VER)"
  python3 - "$VERSION" <<'PY'
import json, pathlib, re, sys
ver = sys.argv[1]

cargo = pathlib.Path("Cargo.toml")
txt = cargo.read_text()
new_txt, n = re.subn(
    r'(\[workspace\.package\]\nversion\s*=\s*")[^"]+(")',
    rf'\g<1>{ver}\g<2>',
    txt,
    count=1,
)
assert n == 1, "failed to update [workspace.package] version in Cargo.toml"
cargo.write_text(new_txt)

pkg_path = pathlib.Path("web/package.json")
if pkg_path.exists():
    pkg = json.loads(pkg_path.read_text())
    pkg["version"] = ver
    pkg_path.write_text(json.dumps(pkg, indent="\t") + "\n")

lock_path = pathlib.Path("web/package-lock.json")
if lock_path.exists():
    lock = json.loads(lock_path.read_text())
    lock["version"] = ver
    if isinstance(lock.get("packages"), dict) and isinstance(lock["packages"].get(""), dict):
        lock["packages"][""]["version"] = ver
    lock_path.write_text(json.dumps(lock, indent=2) + "\n")
PY
fi

echo "==> Running vulnerability & CVE scans (medium/high/critical blocking)"
if command -v grype >/dev/null 2>&1; then
  grype file:"$ROOT/Cargo.lock" --fail-on medium
  if [[ -f "$ROOT/web/package-lock.json" ]]; then
    grype file:"$ROOT/web/package-lock.json" --fail-on medium
  fi
fi
if command -v cargo-audit >/dev/null 2>&1; then
  cargo audit --deny warnings
fi

echo "==> Running workspace tests (100% pure-Rust CLI, zero Go/Bun required)"
cargo test --workspace --exclude lattice-pty --quiet
cargo test -p lattice-pty --no-default-features --quiet

echo "==> Running Web UI tests & production build ($TAG)"
(cd "$ROOT/web" && node --test tests/*.test.mjs && npm run build && npm run build:host)

echo "==> Building release binary ($TAG)"
cargo build --release -p lattice

echo "==> Packaging CLI binary & Web UI release archive ($TAG)"
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64) ARCH="x86_64" ;;
  arm64|aarch64) ARCH="aarch64" ;;
esac
ASSET_NAME="lattice-${OS}-${ARCH}"
WEB_ASSET_NAME="lattice-web-${TAG}.tar.gz"
DIST_DIR="$ROOT/dist"
mkdir -p "$DIST_DIR"

cp "$ROOT/target/release/lattice" "$DIST_DIR/$ASSET_NAME"
chmod 755 "$DIST_DIR/$ASSET_NAME"
"$DIST_DIR/$ASSET_NAME" --version

if command -v grype >/dev/null 2>&1; then
  echo "==> Scanning compiled CLI binary with grype"
  grype file:"$DIST_DIR/$ASSET_NAME" --fail-on medium
fi

(cd "$ROOT/web" && tar -czf "$DIST_DIR/$WEB_ASSET_NAME" \
  --exclude="node_modules" --exclude=".svelte-kit" \
  package.json package-lock.json *.mjs build)

sha256_file() {
  local target="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$target"
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$target"
  else
    echo "error: neither sha256sum nor shasum found" >&2
    return 1
  fi
}

(cd "$DIST_DIR" && sha256_file "$ASSET_NAME" > "${ASSET_NAME}.sha256" && sha256_file "$WEB_ASSET_NAME" > "${WEB_ASSET_NAME}.sha256")
echo "==> Packaged:"
ls -lh "$DIST_DIR/$ASSET_NAME" "$DIST_DIR/${ASSET_NAME}.sha256" "$DIST_DIR/$WEB_ASSET_NAME" "$DIST_DIR/${WEB_ASSET_NAME}.sha256"
cat "$DIST_DIR/${ASSET_NAME}.sha256" "$DIST_DIR/${WEB_ASSET_NAME}.sha256"

if [[ "$NO_PUSH" -eq 1 ]]; then
  echo "==> --no-push set; skipping git tag and GitHub Release upload."
  exit 0
fi

# Ensure annotated git tag exists at current HEAD and push tag (fall back to last commit author if git identity unset)
TAG_NAME_FALLBACK="$(git config user.name 2>/dev/null || git log -1 --format='%an' 2>/dev/null || echo 'Lattice Release')"
TAG_EMAIL_FALLBACK="$(git config user.email 2>/dev/null || git log -1 --format='%ae' 2>/dev/null || echo 'release@lattice.local')"
if git rev-parse "$TAG" >/dev/null 2>&1; then
  git -c user.name="$TAG_NAME_FALLBACK" -c user.email="$TAG_EMAIL_FALLBACK" tag -fa "$TAG" -m "Lattice CLI $TAG"
else
  git -c user.name="$TAG_NAME_FALLBACK" -c user.email="$TAG_EMAIL_FALLBACK" tag -a "$TAG" -m "Lattice CLI $TAG"
fi
git push origin "$TAG" --force

NOTES="Lattice ${TAG} (private release — CLI + Web UI)
- Pure-Rust Fjall LSM storage (zero C SQLite, 0 CVEs)
- Zero-script native automation: multi-lane durable queues, loops, webhooks, adapters, flows, Vault secrets, and durable agent messaging
- Post-quantum TLS 1.3 (X25519MLKEM768) double-wrapped mTLS with UI & CLI toggles, cert upload, live test connection, and automatic safe fallback to primary transport
- Simple local-only Mesh RBAC boolean exposure policy on every feature with read-only multi-node Web UI visibility
- Extreme Slow-4G Web UI optimization (in-memory Brotli/Gzip LRU, immutable caching, zero-duplicate WS tab return) & Ovis mobile floating translucent jump-to-bottom arrow
- TUI right-click context menu & pane closing polish across viewport, sidebar, drag-release, and confirm flows

Install / Upgrade:
\`lattice upgrade\`"

if gh release view "$TAG" -R "$REPO" >/dev/null 2>&1; then
  echo "==> Updating existing private GitHub Release $TAG"
  gh release upload "$TAG" \
    "$DIST_DIR/$ASSET_NAME" "$DIST_DIR/${ASSET_NAME}.sha256" \
    "$DIST_DIR/$WEB_ASSET_NAME" "$DIST_DIR/${WEB_ASSET_NAME}.sha256" \
    -R "$REPO" --clobber
  gh release edit "$TAG" -R "$REPO" --title "Lattice $TAG" --notes "$NOTES"
else
  echo "==> Creating private GitHub Release $TAG"
  gh release create "$TAG" \
    "$DIST_DIR/$ASSET_NAME" "$DIST_DIR/${ASSET_NAME}.sha256" \
    "$DIST_DIR/$WEB_ASSET_NAME" "$DIST_DIR/${WEB_ASSET_NAME}.sha256" \
    -R "$REPO" \
    --title "Lattice $TAG" \
    --notes "$NOTES"
fi

echo "✓ Published private release $TAG to https://github.com/$REPO/releases/tag/$TAG"
