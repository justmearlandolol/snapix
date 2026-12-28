#!/usr/bin/env bash
set -euo pipefail

REPO="justmearlandolol/snapix"
INSTALL_BIN="${HOME}/.local/bin"
INSTALL_APPS="${HOME}/.local/share/applications"
INSTALL_ICONS="${HOME}/.local/share/icons/hicolor/256x256/apps"
AUTOSTART_FILE="${HOME}/.config/autostart/snapix.desktop"

ARCH="$(uname -m)"
case "${ARCH}" in
  x86_64)
    TARGET="x86_64-unknown-linux-gnu"
    ;;
  *)
    echo "Error: Unsupported architecture '${ARCH}'. Snapix currently publishes binaries for x86_64-unknown-linux-gnu only." >&2
    exit 1
    ;;
esac

for cmd in curl tar sha256sum; do
  if ! command -v "${cmd}" >/dev/null 2>&1; then
    echo "Error: Required command '${cmd}' is not installed." >&2
    exit 1
  fi
done

ASSET_NAME="snapix-${TARGET}.tar.gz"
CHECKSUM_NAME="${ASSET_NAME}.sha256"

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

echo "Fetching latest Snapix release metadata from GitHub..."
LATEST_JSON="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest")"

ASSET_URL="$(printf '%s' "${LATEST_JSON}" | sed -n "s/.*\"browser_download_url\": *\"\([^\"]*${ASSET_NAME}\)\".*/\1/p" | head -n 1)"
CHECKSUM_URL="$(printf '%s' "${LATEST_JSON}" | sed -n "s/.*\"browser_download_url\": *\"\([^\"]*${CHECKSUM_NAME}\)\".*/\1/p" | head -n 1)"

if [[ -z "${ASSET_URL}" || -z "${CHECKSUM_URL}" ]]; then
  echo "Error: Could not find ${ASSET_NAME} or ${CHECKSUM_NAME} in the latest GitHub Release." >&2
  exit 1
fi

echo "Downloading ${ASSET_NAME}..."
curl -fsSL -o "${TMP_DIR}/${ASSET_NAME}" "${ASSET_URL}"
echo "Downloading ${CHECKSUM_NAME}..."
curl -fsSL -o "${TMP_DIR}/${CHECKSUM_NAME}" "${CHECKSUM_URL}"

echo "Verifying SHA256 checksum..."
(cd "${TMP_DIR}" && sha256sum -c "${CHECKSUM_NAME}")

echo "Extracting archive..."
tar -xzf "${TMP_DIR}/${ASSET_NAME}" -C "${TMP_DIR}"

mkdir -p "${INSTALL_BIN}" "${INSTALL_APPS}" "${INSTALL_ICONS}"

install -m 0755 "${TMP_DIR}/snapix" "${INSTALL_BIN}/snapix"
install -m 0644 "${TMP_DIR}/snapix.desktop" "${INSTALL_APPS}/snapix.desktop"
install -m 0644 "${TMP_DIR}/snapix-icon.png" "${INSTALL_ICONS}/snapix.png"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "${INSTALL_APPS}" >/dev/null 2>&1 || true
fi

echo ""
echo "Snapix installed successfully!"
echo "  Binary:   ${INSTALL_BIN}/snapix"
echo "  Launcher: ${INSTALL_APPS}/snapix.desktop"
echo "  Icon:     ${INSTALL_ICONS}/snapix.png"
echo ""
case ":${PATH}:" in
  *":${INSTALL_BIN}:"*) ;;
  *)
    echo "Note: Add ${INSTALL_BIN} to your PATH to run 'snapix' from any terminal:"
    echo "  export PATH=\"\$HOME/.local/bin:\$PATH\""
    echo ""
    ;;
esac
echo "To uninstall Snapix:"
echo "  rm -f \"${INSTALL_BIN}/snapix\" \"${INSTALL_APPS}/snapix.desktop\" \"${INSTALL_ICONS}/snapix.png\" \"${AUTOSTART_FILE}\""
