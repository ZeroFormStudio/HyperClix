#!/usr/bin/env bash
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
    echo "Run as root: sudo $0" >&2
    exit 1
fi

systemctl stop hyperclix-p2pd.service 2>/dev/null || true
rm -f \
    /usr/libexec/hyperclix-p2pd \
    /usr/bin/hyperclixd \
    /usr/bin/hyperclix-ui \
    /usr/lib/sysusers.d/hyperclix-p2p.conf \
    /usr/share/dbus-1/system.d/xyz.zeroform.HyperClix.P2P.conf \
    /usr/share/dbus-1/system-services/xyz.zeroform.HyperClix.P2P.service \
    /usr/lib/systemd/system/hyperclix-p2pd.service \
    /usr/share/polkit-1/actions/xyz.zeroform.hyperclix.policy \
    /usr/share/polkit-1/rules.d/50-xyz.zeroform.hyperclix.rules \
    /usr/lib/NetworkManager/conf.d/90-hyperclix-unmanaged.conf \
    /etc/NetworkManager/conf.d/90-hyperclix-unmanaged.conf \
    /usr/lib/systemd/user/hyperclixd.service \
    /usr/share/dbus-1/services/xyz.zeroform.HyperClix.Daemon.service \
    /usr/share/applications/xyz.zeroform.HyperClix.desktop \
    /usr/share/icons/hicolor/256x256/apps/xyz.zeroform.HyperClix.png \
    /usr/share/icons/hicolor/128x128/apps/xyz.zeroform.HyperClix.png \
    /usr/share/icons/hicolor/32x32/apps/xyz.zeroform.HyperClix.png \
    /usr/share/licenses/hyperclix/LICENSE \
    /usr/share/licenses/hyperclix/THIRD-PARTY-LICENSES.txt
rmdir /usr/share/licenses/hyperclix 2>/dev/null || true
update-desktop-database /usr/share/applications 2>/dev/null || true
gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
systemctl daemon-reload
systemctl reload dbus.service 2>/dev/null || true
if systemctl is-active --quiet NetworkManager.service; then
    nmcli general reload conf 2>/dev/null || systemctl reload NetworkManager.service 2>/dev/null || true
fi

echo "HyperClix uninstalled (user data in ~/.local/share/hyperclix preserved)."
