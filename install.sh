#!/bin/sh
set -eu

# Default release repository (override via FACET_REPO for forks or mirrors).
FACET_REPO="${FACET_REPO:-zyncdin/facet}"
FACET_VERSION="${FACET_VERSION:-latest}"
FACET_INSTALL_DIR="${FACET_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      *)
        echo "Unsupported Linux architecture: $ARCH" >&2
        echo "Build from source instead: cargo install --path crates/facet-cli --locked" >&2
        exit 1
        ;;
    esac
    ;;
  Darwin)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-apple-darwin" ;;
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      *)
        echo "Unsupported macOS architecture: $ARCH" >&2
        echo "Build from source instead: cargo install --path crates/facet-cli --locked" >&2
        exit 1
        ;;
    esac
    ;;
  MINGW*|MSYS*|CYGWIN*)
    echo "This is Windows. Install from PowerShell instead:" >&2
    echo "  irm https://github.com/${FACET_REPO}/releases/latest/download/install.ps1 | iex" >&2
    exit 1
    ;;
  *)
    echo "Unsupported OS: $OS ($ARCH)" >&2
    echo "Build from source instead: cargo install --path crates/facet-cli --locked" >&2
    exit 1
    ;;
esac

ARCHIVE="facet-${TARGET}.tar.gz"
if [ -n "${FACET_BASE_URL:-}" ]; then
  # A mirror, or a folder served on the local network: wherever the release files lie.
  BASE_URL="${FACET_BASE_URL%/}"
elif [ "$FACET_VERSION" = "latest" ] || [ -z "$FACET_VERSION" ]; then
  BASE_URL="https://github.com/${FACET_REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${FACET_REPO}/releases/download/${FACET_VERSION}"
fi

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

download() {
  url="$1"
  out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url" -o "$out"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$out" "$url"
  else
    echo "Error: curl or wget is required to download Facet." >&2
    exit 1
  fi
}

echo "Downloading ${ARCHIVE} from ${BASE_URL}..."
download "${BASE_URL}/${ARCHIVE}" "${TMP_DIR}/${ARCHIVE}"
download "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"

EXPECTED_HASH="$(awk -v file="$ARCHIVE" '$2 == file || $2 == "*" file { print tolower($1); exit }' "${TMP_DIR}/SHA256SUMS.txt")"
if [ -z "$EXPECTED_HASH" ]; then
  echo "Error: could not find checksum entry for ${ARCHIVE} in SHA256SUMS.txt" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_HASH="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{ print tolower($1) }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_HASH="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{ print tolower($1) }')"
else
  echo "Error: sha256sum or shasum is required to verify download integrity." >&2
  exit 1
fi

if [ "$ACTUAL_HASH" != "$EXPECTED_HASH" ]; then
  echo "Checksum mismatch for ${ARCHIVE}!" >&2
  echo "  expected: ${EXPECTED_HASH}" >&2
  echo "  actual  : ${ACTUAL_HASH}" >&2
  exit 1
fi

mkdir -p "$FACET_INSTALL_DIR"
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "$TMP_DIR"
if [ -x "${FACET_INSTALL_DIR}/facet" ]; then
  "${FACET_INSTALL_DIR}/facet" daemon stop --all >/dev/null 2>&1 || true
fi
# The new program is put beside the old one and then takes its name in one step. A program
# that is running cannot be written over, but it can be replaced: what runs goes on running,
# and whatever starts next is the new one.
cp "${TMP_DIR}/facet" "${FACET_INSTALL_DIR}/.facet.new.$$"
chmod 755 "${FACET_INSTALL_DIR}/.facet.new.$$"
mv -f "${FACET_INSTALL_DIR}/.facet.new.$$" "${FACET_INSTALL_DIR}/facet"

echo "Installed: $("${FACET_INSTALL_DIR}/facet" --version)"

case ":${PATH:-}:" in
  *":${FACET_INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Add Facet to your PATH (in ~/.zshrc or ~/.bashrc):"
    echo "  export PATH=\"${FACET_INSTALL_DIR}:\$PATH\""
    ;;
esac

echo ""
echo "See it work, with nothing to set up:  facet demo"
echo "Use it in a repository of yours:      cd your-repo && facet install"
