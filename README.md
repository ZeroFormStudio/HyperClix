# HyperClix

**English** | [简体中文](README.zh-CN.md)

An independent, open-source Linux cross-device interconnect client compatible with Xiaomi HyperConnect / Lyra protocols. Built with a **Rust** backend daemon and protocol stack, a **Tauri 2 + React 19 + TypeScript + Tailwind CSS v4** desktop client, **FFmpeg VA-API** hardware-accelerated decoding, and a **WebGL2 NV12/YUV420P** shader renderer.

> [!NOTE]
> HyperClix is an independent open-source implementation with no official affiliation with Xiaomi Inc. and is under active development.
> Currently tested on China ROM / CN Xiaomi accounts — Global & EEA ROM testers and feedback are very welcome!

<p align="center">
  <img src="docs/screenshots/screen-and-apps.jpg" alt="HyperClix screen mirroring alongside a standalone phone app window on Linux" width="100%" />
  <br />
  <em>Screen mirroring and a resizable standalone phone app window running natively on Linux</em>
</p>

---

## Key Features

| Module | Description |
| :--- | :--- |
| **LAN Discovery & Auth** | `mdns-sd` discovery, same-account QR sign-in with multi-profile certificate auth (`PC` / `OTHER_PC`), and encrypted KCP transport |
| **Pairing-Free BLE & BLE → LAN** | Unprivileged Linux `AF_BLUETOOTH` L2CAP ATT direct connection (no OS pairing prompt), with direct link upgrade from BLE to LAN or Wi-Fi Direct |
| **Concurrent Wi-Fi Direct** | Creates dedicated virtual interfaces `hcp2p0..7` via `hyperclix-p2pd` in GC mode **without interrupting host Wi-Fi or internet connectivity**, with automatic fallback to LAN |
| **MiShare File Transfer** | Bidirectional file transfer (MiExpress TCP + AES-128-GCM) over both LAN and Wi-Fi Direct |
| **Screen Mirror & Standalone App Windows** | H.264/HEVC VA-API hardware decoding (one-click switch to software decode in Settings) + zero-copy WebGL2 YUV rendering, keyboard/mouse & CJK IME input, file drag-and-drop, independent local viewer volume (muted by default), and resizable standalone app windows that preserve phone-native DPI |
| **Cross-Device Clipboard** | Background bidirectional sync (text, HTML, images, files) inside `hyperclixd`, automatically supporting Wayland (`ext-data-control-v1` / `zwlr-data-control-v1`) and X11 / Ubuntu GNOME XWayland (`XFixes`) |
| **App Relay** | Tracks the phone's active relay state for one-click handoff to standalone app windows, browser URLs, and documents |
| **Cross-Device Calling** | Answer, decline, hold/resume, mute, transfer back to phone, or place cellular calls from Linux over LAN, with interactive desktop incoming-call notifications (`org.freedesktop.Notifications`) and full-duplex 16 kHz PipeWire audio (`DistAudio` WFD RTSP/RTP + AES-128-ECB) |
| **Phone Camera & Virtual Webcam** | Wireless preview of front/rear phone cameras with optional native PipeWire virtual webcam output |
| **Background Daemon & System Tray** | `hyperclixd` (Session D-Bus + `OwnedFd` raw stream handoff + `StatusNotifierItem` tray) + `hyperclix-p2pd` (non-root capability sandbox + Polkit + `rtnetlink` + `dhcproto`); closing the main UI frees WebKit/GPU memory while keeping background connectivity alive |
| **Modern Desktop Client** | Thin Tauri 2 + React 19 + Tailwind v4 UI with first-run setup wizard, community-extensible i18n (`ui/src/locales/*.json`), light/dark themes, expandable per-app window size editor, unified real-time `daemon` + `ui` Logs viewer with live capture-level switching, version mismatch & update checks, and standalone WebGL2 viewer windows |

---

## Screenshots

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/file-transfer.jpg" alt="MiShare File Transfer" />
      <br />
      <sub><strong>MiShare File Transfer</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/clipboard.jpg" alt="Cross-Device Clipboard" />
      <br />
      <sub><strong>Cross-Device Clipboard</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/phone-camera.jpg" alt="Wireless Phone Camera" />
      <br />
      <sub><strong>Phone Camera Preview</strong></sub>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/interconnectivity-card.jpg" alt="Native Xiaomi Interconnectivity recognition on phone" width="260" />
      <br />
      <sub><strong>Native Interconnectivity Recognition</strong> (phone sees Linux as a native PC)</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/clipboard-pasting.jpg" alt="Pasting synced image from Linux on phone" width="260" />
      <br />
      <sub><strong>Native Clipboard Handoff</strong> (pasting directly from Linux on phone)</sub>
    </td>
  </tr>
</table>

---

## Architecture (`xyz.zeroform.HyperClix`)

HyperClix uses a layered Rust workspace with strict privilege separation so all primary application logic runs as a regular unprivileged user:

- **`crates/hyperclix-proto`**: Wire-level `.proto` (`prost`) schemas and low-level framing (Lyra / Auth / Mirror / Camera / Calling / Clipboard / MiShare) with zero networking or media dependencies.
- **`crates/hyperclix-media`**: Interface-bound (`SO_BINDTODEVICE`) LAN/P2P socket helpers, WFD RTSP/RTP bridge, full-duplex PipeWire call audio (`call-audio` feature), and optional `libav` (VA-API hardware decode first, zero-`sws_scale` NV12/YUV420P planar output) / ALSA / PipeWire playback pipeline (`decode` feature).
- **`crates/hyperclix-ipc`**: `xyz.zeroform.HyperClix` D-Bus contract, DTOs, and lightweight `DaemonClient`.
- **`crates/hyperclix-core`**: Multi-account identity & certificates, transports (LAN KCP / pairing-free BLE L2CAP ATT / Wi-Fi Direct), session state machine, and all interconnect features including cross-device calling (no FFmpeg or ALSA dependency).
- **`crates/hyperclixd`** (`systemd --user` daemon):
  - Owns Session D-Bus name `xyz.zeroform.HyperClix.Daemon` (`/xyz/zeroform/HyperClix/Daemon`), managing accounts, sessions, Wayland/X11 clipboard bridge, cross-device calling with interactive incoming-call notifications, system tray (`ksni` `StatusNotifierItem`), MiShare, relay, unified log streaming, and media sessions (no FFmpeg / ALSA / GTK / WebKit dependencies).
  - Streams raw compressed MPEG-TS / H.264 / HEVC over Unix `socketpair` + D-Bus SCM_RIGHTS `OwnedFd` to the frontend, automatically reclaiming streams if a viewer window closes or crashes; stays running in the background after the main window is closed.
- **`crates/hyperclix-p2pd`** (System D-Bus non-root capability sandbox, on-demand activation, auto-exit when idle, zero `core` / OpenSSL / FFmpeg dependencies):
  - Runs as dedicated unprivileged system user `hyperclix-p2p` with only `CAP_NET_ADMIN` + `CAP_NET_RAW`, hardened via `ProtectSystem=strict`, `ProtectHome=yes`, and `NoNewPrivileges=yes`.
  - Uses `rtnetlink`, `dhcproto` + `etherparse`, and a private `wpa_supplicant` instance strictly scoped to `hcp2p0..7`, gated by Polkit (`xyz.zeroform.hyperclix.p2p.join`), and monitors `NameOwnerChanged` for automatic cleanup without touching the host's primary Wi-Fi interface, default route, or DNS.
  - Includes a `--stdio` fallback mode: when running from source without system services installed, automatically falls back to `pkexec hyperclix-p2pd --stdio`.
- **`crates/hyperclix-ui` + `ui/`**: Thin Tauri 2 + React 19 + TypeScript + Tailwind CSS v4 desktop client (Application ID: `xyz.zeroform.HyperClix`) with an authenticated `127.0.0.1` binary WebSocket frame pump and WebGL2 NV12/YUV420P renderer.
- **`packaging/`**: systemd, D-Bus, Polkit, and NetworkManager unmanaged-device configs plus install/uninstall scripts.

---

## Requirements

Supports **Wayland and X11 Linux desktops** (KDE Plasma, GNOME / Ubuntu, Sway, Hyprland, XFCE, etc.). Clipboard sync prefers Wayland `ext-data-control-v1` / `zwlr-data-control-v1` and automatically falls back to X11/XWayland `XFixes` on X11 and Ubuntu GNOME Wayland. File pickers use `xdg-desktop-portal`.

### Build Dependencies

- **Rust**: `1.100+` (see [rust-toolchain.toml](rust-toolchain.toml))
- **Node.js & pnpm**: Node `24+`, `pnpm` (for building `ui/`)
- **Toolchain**: C compiler, `pkg-config`, `libclang`, `protoc` (Protobuf compiler)
- **System Development Libraries**:
  - OpenSSL (`libssl` / `libcrypto`)
  - FFmpeg 9 dev libraries (`libavcodec`, `libavformat`, `libavutil`, `libswscale`, `libswresample`)
  - ALSA dev library (`libasound`)
  - PipeWire dev library (`libpipewire-0.3`)
  - Tauri 2 Linux libraries: `webkit2gtk-4.1`, `gtk3`, `librsvg`

### Runtime Dependencies

- **Bluetooth discovery**: BlueZ (`bluetoothd`)
- **Concurrent Wi-Fi Direct**: `iw`, `wpa_supplicant`, `wpa_cli` (`pkexec` needed when running uninstalled from source)
- **Hardware video decoding (recommended)**: VA-API driver (AMD/Intel iGPU or Mesa VA-API; falls back to CPU decode automatically)
- **Virtual webcam & call audio (optional)**: PipeWire (native `Video/Source` camera node without kernel modules, plus full-duplex voice call speaker/microphone audio)

---

## Build, Install & Run

### 1. Build Frontend & Release Binaries

```sh
pnpm --dir ui install
pnpm --dir ui build
cargo build --workspace --release
```

### 2. Install Sandboxed System Services (Recommended)

Avoids repeated elevation prompts for Wi-Fi Direct:

```sh
sudo ./packaging/install.sh
systemctl --user daemon-reload
systemctl --user enable --now hyperclixd.service
```

Uninstall:

```sh
sudo ./packaging/uninstall.sh
```

### 3. Run Directly from Source (No Install Required, Auto `--stdio` Fallback)

```sh
./run.sh
```

### Arch Linux (AUR)

Community packages maintained by [@Nixie24](https://github.com/Nixie24/hyperclix-aur):

- [`hyperclix`](https://aur.archlinux.org/packages/hyperclix) — builds from source
- [`hyperclix-bin`](https://aur.archlinux.org/packages/hyperclix-bin) — prebuilt binary package

```sh
# Build from source
yay -S hyperclix

# Or install the prebuilt binary
yay -S hyperclix-bin
```

In-tree PKGBUILD templates (`packaging/aur/hyperclix/` and `packaging/aur/hyperclix-git/`) are also provided in this repository.

### Flatpak

Prebuilt `x86_64` and `aarch64` `.flatpak` bundles are published on [GitHub Releases](https://github.com/ZeroFormStudio/HyperClix/releases) (packaging manifest maintained in [ZeroFormStudio/HyperClix-flatpak](https://github.com/ZeroFormStudio/HyperClix-flatpak)):

```sh
flatpak install --user hyperclix-*-linux-*.flatpak
flatpak run xyz.zeroform.HyperClix
```

### Troubleshooting: Invisible or Flickering Window on NVIDIA

WebKitGTK transparent windows can fail to composite on NVIDIA proprietary drivers (`Failed to create GBM buffer ... Invalid argument`; the window stays invisible or flickers). HyperClix already builds the main window opaque on X11; on Wayland, opt out of the translucent shell via:

```sh
HYPERCLIX_OPAQUE_WINDOW=1 ./run.sh
# Flatpak:
flatpak run --env=HYPERCLIX_OPAQUE_WINDOW=1 xyz.zeroform.HyperClix
```

---

## Community & Contact

- **Discussions & Q&A (Global)**: [GitHub Discussions](https://github.com/ZeroFormStudio/HyperClix/discussions) — feature ideas, setup help, and Global/EEA ROM feedback
- **Bug Reports**: [GitHub Issues](https://github.com/ZeroFormStudio/HyperClix/issues)
- **China User Group (QQ)**: `1125603255`
- **Email**: [contact@zeroform.xyz](mailto:contact@zeroform.xyz) (maintainer & rights-holder contact)

---

## Data & Log Paths

Follows the XDG Base Directory specification (resolved via `directories`):

| Purpose | Default Path | Env Override |
| :--- | :--- | :--- |
| App config (theme, device name, automation, saved app window sizes) | `~/.config/hyperclix/config.json` | `$XDG_CONFIG_HOME/hyperclix/config.json` |
| Multi-account credentials & device certificates | `~/.local/share/hyperclix/accounts/` | `$XDG_DATA_HOME/hyperclix/accounts/` |
| Received files | `~/.local/share/hyperclix/received/` | `$XDG_DATA_HOME/hyperclix/received/` |
| Clipboard cache | `~/.cache/hyperclix/clipboard/` | `$XDG_CACHE_HOME/hyperclix/` |
| Unified structured logs (`app-*.log`, `ui-*.log`) | `~/.local/state/hyperclix/logs/` | `$XDG_STATE_HOME/hyperclix/logs/` |

Log verbosity can be changed live in the **Logs** tab (`ERROR` / `WARN` / `INFO` / `DEBUG` / `TRACE`), or set at startup via environment variable:

```sh
HYPERCLIX_LOG=debug ./run.sh
```

---

## Disclaimer & Legal Notice

> [!IMPORTANT]
> **Before using HyperClix, the client requires you to read and accept the End-User License Agreement (EULA). Building, distributing, or using this project's source code or binaries indicates that you understand and agree to the following terms.**

1. **Non-Affiliation & Trademarks**
   - HyperClix is a completely independent, third-party open-source project and is **not affiliated with, partnered with, authorized by, sponsored by, or endorsed by Xiaomi Inc. or any of its affiliates**.
   - Product names and trademarks mentioned in this repository—such as "Xiaomi", "HyperOS", "MIUI", "MiShare", and "Lyra"—are the property of their respective owners and are referenced solely to describe interoperability.
   - This repository **contains no** vendor proprietary binaries, closed-source libraries, official application assets, private keys, or copyrighted upstream code; all code is an independent original open-source implementation for cross-platform interoperability.

2. **Lawful & Personal Interoperability Use**
   - This project is intended for cross-device interoperability between Linux and mobile devices that **you legally own or are explicitly authorized to use**.
   - You must not use this project for unauthorized access to other people's devices, bypassing security controls, impersonating official clients commercially, automated abuse, or any activity that violates applicable laws or device vendor terms of service.

3. **Account & Privacy Notice**
   - HyperClix runs **no third-party cloud relay servers**. QR sign-in is initiated by the user directly with the upstream authentication endpoints, and resulting credentials/certificates are stored locally with restricted permissions. LAN, Bluetooth, and Wi-Fi Direct transfers occur directly between local devices.
   - Signing in with a third-party client may trigger upstream risk controls or conflict with certain terms of service. You are solely responsible for evaluating and assuming any resulting account or compatibility risks.

4. **No Warranty / Limitation of Liability**
   - This software is provided **"AS-IS"** without warranty of any kind, express or implied, including but not limited to merchantability, fitness for a particular purpose, continued availability, or non-infringement. Upstream OS updates or protocol changes may break some or all features at any time.
   - To the maximum extent permitted by applicable law, the authors and contributors shall not be liable for any direct, indirect, incidental, special, or consequential damages (including data loss, system issues, network disruption, or account restrictions) arising from the use or inability to use this software.

5. **Takedown / Rights-Holder Contact**
   - If any trademark, copyright, or rights holder believes content in this repository infringes their rights, please contact us via GitHub Issues or [contact@zeroform.xyz](mailto:contact@zeroform.xyz) and we will review and address it promptly.

---

## License

Licensed under the [MIT License](LICENSE).
