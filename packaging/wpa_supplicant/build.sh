#!/usr/bin/env bash
# Build a wpa_supplicant that accepts the internal `p2p_group` network field.
#
# HyperClix needs that field to keep a virtual interface in P2P-client mode while
# the host station stays associated. On hardware that permits only one `managed`
# interface (e.g. Realtek RTL8852CE), a plain station network would force the
# interface to switch back to `managed` and fail.
#
# Usage:
#   ./build.sh                 # build and install as hyperclix-wpa_supplicant
#   PREFIX=/usr/local ./build.sh
#   HOSTAP_VERSION=2.12 ./build.sh
set -euo pipefail

HOSTAP_VERSION="${HOSTAP_VERSION:-2.12}"
PREFIX="${PREFIX:-/usr/local}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PATCH="${SCRIPT_DIR}/p2p-group.patch"
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

echo "==> Fetching hostap ${HOSTAP_VERSION}"
curl -fsSL --max-time 300 \
  "https://w1.fi/releases/wpa_supplicant-${HOSTAP_VERSION}.tar.gz" \
  -o "${WORK}/wpa.tgz"
tar xzf "${WORK}/wpa.tgz" -C "${WORK}"

SRC="${WORK}/wpa_supplicant-${HOSTAP_VERSION}"
echo "==> Applying p2p_group network field patch"
patch -d "${SRC}" -p1 < "${PATCH}"

echo "==> Configuring"
cat >"${SRC}/wpa_supplicant/.config" <<'EOF'
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_CTRL_IFACE=y
CONFIG_TLS=internal
CONFIG_INTERNAL_LIBTOMMATH=y
CONFIG_P2P=y
CONFIG_WPS=y
CONFIG_AP=y
CONFIG_IEEE80211N=y
CONFIG_IEEE80211AC=y
EOF

echo "==> Building"
make -C "${SRC}/wpa_supplicant" -j"$(nproc)" wpa_supplicant

echo "==> Installing to ${PREFIX}/bin/hyperclix-wpa_supplicant"
install -d "${PREFIX}/bin"
install -m 0755 "${SRC}/wpa_supplicant/wpa_supplicant" \
  "${PREFIX}/bin/hyperclix-wpa_supplicant"

echo "==> Verifying p2p_group support"
probe="$(mktemp)"
cat >"${probe}" <<'EOF'
ctrl_interface=/run/hyperclix-wpa-probe
p2p_disabled=1
network={
    ssid="DIRECT-probe"
    psk="12345678"
    p2p_group=1
}
EOF
if "${PREFIX}/bin/hyperclix-wpa_supplicant" -D nl80211 -i __missing__ \
  -c "${probe}" 2>&1 | grep -q "unknown network field 'p2p_group'"; then
  echo "ERROR: patch was not applied" >&2
  exit 1
fi
rm -f "${probe}"

echo "Done. hyperclix-p2pd prefers hyperclix-wpa_supplicant automatically."
