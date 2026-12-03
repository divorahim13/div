#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:-1.1.0}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "${OS_RAW}" in
  Linux*)  OS_NAME="linux"; RT_LIB="libdiv_rt.so" ;;
  Darwin*) OS_NAME="macos"; RT_LIB="libdiv_rt.dylib" ;;
  *) echo "Unsupported POSIX OS: ${OS_RAW}" >&2; exit 1 ;;
esac

case "${ARCH_RAW}" in
  x86_64|amd64) ARCH_NAME="x86_64" ;;
  arm64|aarch64) ARCH_NAME="aarch64" ;;
  *) ARCH_NAME="${ARCH_RAW}" ;;
esac

PKG_NAME="div-${VERSION}-${OS_NAME}-${ARCH_NAME}"
DIST_ROOT="${REPO_ROOT}/dist"
STAGE_DIR="${DIST_ROOT}/${PKG_NAME}"
TAR_PATH="${DIST_ROOT}/${PKG_NAME}.tar.gz"
SUMS_PATH="${DIST_ROOT}/SHA256SUMS-${OS_NAME}-${ARCH_NAME}.txt"

echo "[1/4] Building release workspace (14 crates)..."
cargo build --release --workspace

echo "[2/4] Staging release bundle at ${STAGE_DIR}..."
rm -rf "${STAGE_DIR}" "${TAR_PATH}"
mkdir -p "${STAGE_DIR}/bin" "${STAGE_DIR}/docs" "${STAGE_DIR}/examples" "${STAGE_DIR}/editors"

cp "${REPO_ROOT}/target/release/div" "${STAGE_DIR}/bin/div"
chmod +x "${STAGE_DIR}/bin/div"
cp "${REPO_ROOT}/target/release/${RT_LIB}" "${STAGE_DIR}/bin/${RT_LIB}"

cp "${REPO_ROOT}/README.md" "${REPO_ROOT}/CHANGELOG.md" "${REPO_ROOT}/LICENSE" "${STAGE_DIR}/"
cp "${REPO_ROOT}/docs/THE_DIV_BOOK.md" "${REPO_ROOT}/docs/DIV_ABI_V1.md" "${STAGE_DIR}/docs/"
cp -R "${REPO_ROOT}/examples/." "${STAGE_DIR}/examples/"
cp -R "${REPO_ROOT}/editors/vscode-div" "${STAGE_DIR}/editors/vscode-div"
find "${STAGE_DIR}/examples" -type d -name dist -exec rm -rf {} + 2>/dev/null || true

cat <<'EOF' > "${STAGE_DIR}/install.sh"
#!/usr/bin/env bash
set -euo pipefail
INSTALL_DIR="${1:-$HOME/.local/div}"
SOURCE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "Installing DIV to ${INSTALL_DIR}..."
mkdir -p "${INSTALL_DIR}"
cp -R "${SOURCE_DIR}/bin" "${SOURCE_DIR}/docs" "${SOURCE_DIR}/examples" "${SOURCE_DIR}/editors" "${INSTALL_DIR}/"
cp "${SOURCE_DIR}/README.md" "${SOURCE_DIR}/CHANGELOG.md" "${SOURCE_DIR}/LICENSE" "${INSTALL_DIR}/"
chmod +x "${INSTALL_DIR}/bin/div"

echo ""
echo "Add DIV to your PATH:"
echo "  export PATH=\"${INSTALL_DIR}/bin:\$PATH\""
echo ""
echo "Running self-check (div doctor)..."
"${INSTALL_DIR}/bin/div" doctor
EOF
chmod +x "${STAGE_DIR}/install.sh"

echo "[3/4] Archiving ${TAR_PATH}..."
tar -C "${DIST_ROOT}" -czf "${TAR_PATH}" "${PKG_NAME}"

echo "[4/4] Computing SHA-256 checksums..."
if command -v sha256sum >/dev/null 2>&1; then
  (cd "${DIST_ROOT}" && sha256sum "${PKG_NAME}.tar.gz" "${PKG_NAME}/bin/div" "${PKG_NAME}/bin/${RT_LIB}" > "${SUMS_PATH}")
else
  (cd "${DIST_ROOT}" && shasum -a 256 "${PKG_NAME}.tar.gz" "${PKG_NAME}/bin/div" "${PKG_NAME}/bin/${RT_LIB}" > "${SUMS_PATH}")
fi

echo ""
echo "PACKAGED DIV v${VERSION} (${OS_NAME}-${ARCH_NAME}) SUCCESSFULLY!"
cat "${SUMS_PATH}"
