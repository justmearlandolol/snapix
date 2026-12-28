#!/usr/bin/env bash
set -euo pipefail

REPO="justmearlandolol/snapix"
APP_ID="com.justmearlandolol.snapix"
INSTALL_BIN="${HOME}/.local/bin"
INSTALL_APPS="${HOME}/.local/share/applications"
ICON_ROOT="${HOME}/.local/share/icons/hicolor"
INSTALL_DESKTOP="${INSTALL_APPS}/${APP_ID}.desktop"
LEGACY_DESKTOP="${INSTALL_APPS}/snapix.desktop"
LEGACY_ICON="${ICON_ROOT}/256x256/apps/snapix.png"
AUTOSTART_FILE="${HOME}/.config/autostart/snapix.desktop"
ICON_SIZES=(16 24 32 48 64 128 256 512)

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

mkdir -p "${INSTALL_BIN}" "${INSTALL_APPS}"

install -m 0755 "${TMP_DIR}/snapix" "${INSTALL_BIN}/snapix"

# The launcher is installed under the application ID so Cinnamon/GNOME can match
# the running window (same ID, StartupWMClass) to the launcher and its icon.
if [[ ! -f "${TMP_DIR}/${APP_ID}.desktop" ]]; then
  echo "Error: ${APP_ID}.desktop was not found in the release archive." >&2
  exit 1
fi
sed "s|^Exec=snapix$|Exec=${INSTALL_BIN}/snapix|" \
  "${TMP_DIR}/${APP_ID}.desktop" > "${INSTALL_DESKTOP}"
chmod 0644 "${INSTALL_DESKTOP}"

# Install every hicolor size the archive ships so panels, taskbars, the window
# switcher and the application menu all resolve a crisp icon.
installed_sizes=()
for size in "${ICON_SIZES[@]}"; do
  src="${TMP_DIR}/icons/hicolor/${size}x${size}/apps/${APP_ID}.png"
  if [[ -f "${src}" ]]; then
    dst_dir="${ICON_ROOT}/${size}x${size}/apps"
    mkdir -p "${dst_dir}"
    install -m 0644 "${src}" "${dst_dir}/${APP_ID}.png"
    installed_sizes+=("${size}")
  fi
done

if [[ ${#installed_sizes[@]} -eq 0 ]]; then
  # Older archives only carried a single loose PNG; keep such installs working.
  if [[ -f "${TMP_DIR}/snapix-icon.png" ]]; then
    mkdir -p "${ICON_ROOT}/256x256/apps"
    install -m 0644 "${TMP_DIR}/snapix-icon.png" "${ICON_ROOT}/256x256/apps/${APP_ID}.png"
    installed_sizes+=("256")
  else
    echo "Error: No Snapix icon assets were found in the release archive." >&2
    exit 1
  fi
fi

# Remove the earlier launcher/icon layout so the menu does not show duplicates.
rm -f "${LEGACY_DESKTOP}" "${LEGACY_ICON}"

# Compatibility alias for older autostart entries or third-party launchers that
# still reference the historical bare "snapix" icon name.
if [[ -f "${ICON_ROOT}/256x256/apps/${APP_ID}.png" ]]; then
  ln -sf "${APP_ID}.png" "${ICON_ROOT}/256x256/apps/snapix.png"
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "${ICON_ROOT}" >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "${INSTALL_APPS}" >/dev/null 2>&1 || true
fi

echo ""
echo "Snapix installed successfully!"
echo "  Binary:   ${INSTALL_BIN}/snapix"
echo "  Launcher: ${INSTALL_DESKTOP}"
echo "  Icon:     ${ICON_ROOT}/{$(IFS=,; echo "${installed_sizes[*]}")}x*/apps/${APP_ID}.png"
echo ""
echo "Icon not visible in the menu or taskbar? Log out and back in once (or run"
echo "'gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor') so Cinnamon"
echo "reloads its icon cache."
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
echo "  rm -f \"${INSTALL_BIN}/snapix\" \"${INSTALL_DESKTOP}\" \"${AUTOSTART_FILE}\""
echo "  rm -rf \"${ICON_ROOT}\"/{$(IFS=,; echo "${installed_sizes[*]}")}x*/apps/${APP_ID}.png"
