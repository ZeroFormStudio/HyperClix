#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PKG_DIR="$ROOT_DIR/packaging"
BIN_DIR="${BIN_DIR:-$ROOT_DIR/target/release}"
DESTDIR="${DESTDIR:-}"
LICENSE_DIR="${LICENSE_DIR:-/usr/share/licenses/hyperclix}"

if [[ -z "$DESTDIR" && $EUID -ne 0 ]]; then
    echo "Run as root: sudo $0 (or set DESTDIR for staged packaging)" >&2
    exit 1
fi

for bin in hyperclix-p2pd hyperclixd hyperclix-ui; do
    if [[ ! -x "$BIN_DIR/$bin" ]]; then
        echo "Missing release binary: $BIN_DIR/$bin" >&2
        echo "Build first: pnpm --dir ui build && cargo build --release --workspace" >&2
        exit 1
    fi
done

if [[ ! -f "$ROOT_DIR/THIRD-PARTY-LICENSES.txt" ]]; then
    if command -v cargo-about >/dev/null 2>&1; then
        cargo-about generate --workspace --frozen \
            -m "$ROOT_DIR/Cargo.toml" \
            -c "$ROOT_DIR/about.toml" \
            "$ROOT_DIR/packaging/about.hbs" \
            -o "$ROOT_DIR/THIRD-PARTY-LICENSES.txt"
    else
        echo "Missing $ROOT_DIR/THIRD-PARTY-LICENSES.txt" >&2
        echo "Generate it first: cargo about generate --workspace --frozen -c about.toml packaging/about.hbs -o THIRD-PARTY-LICENSES.txt" >&2
        exit 1
    fi
fi

install -Dm755 "$BIN_DIR/hyperclix-p2pd" "$DESTDIR/usr/libexec/hyperclix-p2pd"
install -Dm755 "$BIN_DIR/hyperclixd"     "$DESTDIR/usr/bin/hyperclixd"
install -Dm755 "$BIN_DIR/hyperclix-ui"   "$DESTDIR/usr/bin/hyperclix-ui"

install -Dm644 "$PKG_DIR/hyperclix-p2p.sysusers.conf"          "$DESTDIR/usr/lib/sysusers.d/hyperclix-p2p.conf"
install -Dm644 "$PKG_DIR/xyz.zeroform.HyperClix.P2P.conf"      "$DESTDIR/usr/share/dbus-1/system.d/xyz.zeroform.HyperClix.P2P.conf"
install -Dm644 "$PKG_DIR/xyz.zeroform.HyperClix.P2P.service"   "$DESTDIR/usr/share/dbus-1/system-services/xyz.zeroform.HyperClix.P2P.service"
install -Dm644 "$PKG_DIR/hyperclix-p2pd.service"               "$DESTDIR/usr/lib/systemd/system/hyperclix-p2pd.service"
install -Dm644 "$PKG_DIR/xyz.zeroform.hyperclix.policy"        "$DESTDIR/usr/share/polkit-1/actions/xyz.zeroform.hyperclix.policy"
install -Dm644 "$PKG_DIR/50-xyz.zeroform.hyperclix.rules"      "$DESTDIR/usr/share/polkit-1/rules.d/50-xyz.zeroform.hyperclix.rules"
install -Dm644 "$PKG_DIR/90-hyperclix-unmanaged.conf"          "$DESTDIR/usr/lib/NetworkManager/conf.d/90-hyperclix-unmanaged.conf"

install -Dm644 "$PKG_DIR/hyperclixd.service"                   "$DESTDIR/usr/lib/systemd/user/hyperclixd.service"
install -Dm644 "$PKG_DIR/xyz.zeroform.HyperClix.Daemon.service" "$DESTDIR/usr/share/dbus-1/services/xyz.zeroform.HyperClix.Daemon.service"
install -Dm644 "$PKG_DIR/xyz.zeroform.HyperClix.desktop"       "$DESTDIR/usr/share/applications/xyz.zeroform.HyperClix.desktop"
install -Dm644 "$PKG_DIR/xyz.zeroform.HyperClix.metainfo.xml"  "$DESTDIR/usr/share/metainfo/xyz.zeroform.HyperClix.metainfo.xml"
install -Dm644 "$ROOT_DIR/crates/hyperclix-ui/icons/icon.svg"  "$DESTDIR/usr/share/icons/hicolor/scalable/apps/xyz.zeroform.HyperClix.svg"
install -Dm644 "$ROOT_DIR/crates/hyperclix-ui/icons/icon.png"    "$DESTDIR/usr/share/icons/hicolor/256x256/apps/xyz.zeroform.HyperClix.png"
install -Dm644 "$ROOT_DIR/crates/hyperclix-ui/icons/128x128.png" "$DESTDIR/usr/share/icons/hicolor/128x128/apps/xyz.zeroform.HyperClix.png"
install -Dm644 "$ROOT_DIR/crates/hyperclix-ui/icons/32x32.png"   "$DESTDIR/usr/share/icons/hicolor/32x32/apps/xyz.zeroform.HyperClix.png"
install -Dm644 "$ROOT_DIR/LICENSE"                               "$DESTDIR$LICENSE_DIR/LICENSE"
install -Dm644 "$ROOT_DIR/THIRD-PARTY-LICENSES.txt"              "$DESTDIR$LICENSE_DIR/THIRD-PARTY-LICENSES.txt"

if [[ -z "$DESTDIR" ]]; then
    systemd-sysusers /usr/lib/sysusers.d/hyperclix-p2p.conf
    rm -f /etc/NetworkManager/conf.d/90-hyperclix-unmanaged.conf
    update-desktop-database /usr/share/applications 2>/dev/null || true
    gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
    systemctl daemon-reload
    systemctl reload dbus.service 2>/dev/null || true
    systemctl try-restart hyperclix-p2pd.service 2>/dev/null || true
    if systemctl is-active --quiet NetworkManager.service; then
        nmcli general reload conf 2>/dev/null || systemctl reload NetworkManager.service 2>/dev/null || true
    fi
    echo "HyperClix installed."
    if pgrep -x hyperclixd >/dev/null 2>&1; then
        echo "Restart the running user daemon to complete the upgrade:"
        echo "  systemctl --user daemon-reload && systemctl --user restart hyperclixd.service"
    else
        echo "Enable user daemon: systemctl --user daemon-reload && systemctl --user enable --now hyperclixd.service"
    fi
fi
