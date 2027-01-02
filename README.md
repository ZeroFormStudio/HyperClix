# HyperClix

**English** | [简体中文](README.zh-CN.md)

HyperClix is an open-source desktop client for **Linux and Windows 10/11** that works with **Xiaomi HyperConnect (Lyra)**. Control your phone from your computer, open mobile apps in separate windows, share files and clipboard content, stream phone audio to your PC, answer calls, use the phone camera as a webcam, or pick up a web page where you left off.

HyperClix v2 is rewritten from scratch in **Rust** as a single-process native desktop app. It uses **GPUI** and **gpui-component** for the interface, **Tokio** and **RustCrypto / rustls** for device transport and authentication, and **FFmpeg** for H.264 and HEVC decoding (**VA-API** on Linux, **D3D11VA** on Windows, with automatic fallback to software decoding).

> [!NOTE]
> - HyperClix is an independent open-source project with no official affiliation with Xiaomi Inc.
> - The `main` branch hosts **HyperClix V2**. The previous Tauri-based Linux release is archived on the [`v1` branch](https://github.com/ZeroFormStudio/HyperClix/tree/v1). Because V2 stores account data in a new directory (`account/` instead of `accounts/`), users upgrading from V1 need to sign in via QR code again.
> - Primarily tested on China ROM / CN Xiaomi accounts; Global and EEA feedback is very welcome.

<p align="center">
  <img src="docs/screenshots/overview.png" alt="HyperClix Overview showing a phone connected over the local network and shortcuts to device features" width="100%" />
  <br />
  <em>Check the connection, start mirroring, hand off an app, send files, or toggle clipboard sync and calling from Overview.</em>
</p>

---

## Key Features & Platform Support

| Feature | What you can do | Linux | Windows 10/11 |
| :--- | :--- | :---: | :---: |
| **Device discovery & auth** | Scan a QR code to sign in with the same Xiaomi account (CN / Global / EEA / RU / IN / US). Discover devices over LAN (mDNS), pairing-free BLE (with extended advertisements on supported Windows adapters), or mobile hotspot gateways. Supports deterministic device identity seeds for dual-boot / reinstall reuse and background auto-reconnect after disconnect. | ✅ | ✅ |
| **Concurrent Wi-Fi Direct** | Upgrade BLE sessions to a direct link without dropping your existing Wi-Fi connection (sandboxed `hyperclix-p2pd` GC on Linux, including single-managed radios via `__p2pcl`; native WinRT Autonomous GO on Windows for WDI and WiFiCx drivers). | ✅ | ✅ |
| **Screen mirroring & app windows** | Control your phone with mouse, keyboard, and CJK IME, negotiate up to 60 fps video and lossless 48 kHz LPCM / AAC audio, normalize or reverse scroll direction, drag files into the mirrored screen, open standalone app windows alongside the main screen, and remember per-app window sizes. | ✅ | ✅ |
| **MiShare file transfer** | Drag files into HyperClix to send them to your phone, or send files from the phone's share menu. Track live transfer progress and speed in desktop notifications, open received files or their folder directly, and send from the Windows Explorer context menu (modern & classic). | ✅ | ✅ |
| **Cross-device clipboard** | Sync text, HTML, images, and files in both directions. Toggle sync per device, send text manually, or copy and resend items from session history. | ✅ *(Wayland auto; X11 manual)* | ✅ |
| **App Relay** | Continue using a phone app in a standalone window, open a phone web page in your desktop browser, or pick up a document in a local office app. | ✅ | ✅ |
| **Audio Handoff** | Stream phone media audio to your computer over LAN (RTSP / MPEG-TS with clock sync & latency reporting). Displays track metadata and cover art, supports playback control and 5% volume steps, and integrates with system media controls (MPRIS / SMTC). | ✅ | ✅ |
| **Phone camera & virtual webcam** | Preview front or rear cameras wirelessly with 90° rotation and horizontal mirroring, and register dual on-demand virtual cameras (front & rear) that stream from the phone only when opened by an app. | ✅ *(PipeWire `Video/Source` + optional `v4l2loopback` `YUYV`)* | ✅ *(Preview + Win11 `MFCreateVirtualCamera`\*)* |
| **Cross-device calling** | Answer or decline incoming calls over LAN with desktop notifications, mute mic, hold/resume, or switch back to the phone using default communications audio devices (PipeWire on Linux; WASAPI on Windows). Enable Call Relay on the phone first. | ✅ | ✅ |
| **Phone status & find device** | Monitor phone battery level and toggle ringing the phone from the desktop interface. | ✅ | ✅ |
| **Desktop integration** | Keep sessions alive in the system tray when closing the main window, launch minimized (`--background`) at login (deferred GPUI startup on Windows idle tray), switch light/dark themes and English/Chinese UI, view startup hardware/adapter capabilities, and select/copy live logs. | ✅ | ✅ |

<sub>\* On Windows 11, the `MFCreateVirtualCamera` COM source DLL (`hyperclix_vcam.dll`) is built from source and registered manually with `packaging/windows/camera.ps1`; it is not yet bundled in release `.zip` archives. Windows 10 retains camera preview without virtual camera output.</sub>

---

## Screenshots

<table>
  <tr>
    <td align="center" width="61%">
      <img src="docs/screenshots/screen-mirroring.png" alt="The HyperClix main window and a mirrored Xiaomi 14 screen on a Linux desktop" width="100%" />
      <br />
      <sub><strong>Screen mirroring</strong> · Phone display on Linux</sub>
    </td>
    <td align="center" width="39%">
      <img src="docs/screenshots/screen-and-apps.png" alt="A separate Notes window beside the mirrored screen as the phone pastes content from the computer" width="100%" />
      <br />
      <sub><strong>App windows</strong> · Cross-device paste</sub>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/file-transfer.png" alt="A file sent from the phone's share menu and the desktop notification confirming receipt" width="100%" />
      <br />
      <sub><strong>MiShare file transfer</strong></sub>
    </td>
    <td align="center" width="34%">
      <img src="docs/screenshots/clipboard.png" alt="Clipboard sync controls, target devices, and recent items from the current session" width="100%" />
      <br />
      <sub><strong>Cross-device clipboard</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/phone-camera.png" alt="Live preview from the phone camera showing a yellow plush toy on a desk" width="100%" />
      <br />
      <sub><strong>Phone camera preview</strong></sub>
    </td>
  </tr>
</table>

---

## Architecture

HyperClix v2 is organized as a 4-crate pure-Rust workspace with zero WebView, GTK, OpenSSL, or internal IPC/WebSocket relay overhead:

- **`crates/hyperclix-proto`** — Protobuf wire schemas (`prost`), framing, and AEAD encryption with zero OS dependencies.
- **`crates/hyperclix-core`** — Account auth & P-256 certificates, mDNS/BLE/KCP/Wi-Fi Direct transports, session engine, and all interconnect features, with compile-time `sys/{linux,windows}` backends.
- **`crates/hyperclix-app`** — Single-process native GPUI desktop application combining application state, in-process WFD / Audio Handoff / FFmpeg / PipeWire / WASAPI / virtual camera pipelines, OS tray/clipboard/notifications/media controls, Explorer context menu, and GPU viewer windows.
- **`crates/hyperclix-p2pd`** *(Linux only)* — On-demand, non-root sandboxed System D-Bus helper (`xyz.zeroform.HyperClix.P2P`) that manages isolated `hcp2p*` virtual interfaces via `rtnetlink` and a private `wpa_supplicant` (including `__p2pcl` concurrency on single-managed radios) without touching the host's main Wi-Fi, default route, or DNS.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design and module boundaries.

---

## Requirements

- **Phone** — A Xiaomi / Redmi / POCO phone supporting **Xiaomi HyperConnect** (tested through HyperOS 3 / 4). Available features vary by model, OS version, and account region.
- **Linux (`x86_64` / `aarch64`)** — Wayland and PipeWire are recommended (Ubuntu 24.04+ / Deepin 25+, Fedora / RHEL, Arch Linux, or newer distributions; release builds target `glibc <= 2.38`).
  - **Bluetooth discovery**: BlueZ (`bluetoothd`).
  - **Concurrent Wi-Fi Direct**: `iw`, `wpa_supplicant`, and the `hyperclix-p2pd` system service on a wireless adapter/driver supporting concurrent managed or P2P-client interfaces.
  - **Automatic clipboard sync**: A Wayland compositor with data-control support (`ext-data-control-v1` / `zwlr-data-control-v1`). On X11 or other unsupported desktops, manual text sending and copying from session history remain available.
  - **Virtual camera (optional V4L2)**: PipeWire `Video/Source` works out of the box; for apps requiring a V4L2 device, load `v4l2loopback` (e.g., `sudo modprobe v4l2loopback exclusive_caps=1 card_label="HyperClix Camera"`).
  - **Hardware decoding (recommended)**: VA-API driver (`libva2`, `libva-drm2`, and Intel/AMD Mesa VA-API); falls back to CPU decoding automatically.
- **Windows 10/11 (`x86_64` / `aarch64`)** — Uses built-in WinRT Bluetooth, WinRT Wi-Fi Direct, Win32 clipboard, WASAPI audio, SMTC media controls, and Direct3D 11 (`D3D11VA`). Wi-Fi Direct requires a compatible wireless adapter and driver (disable Windows Mobile Hotspot if active). System virtual camera output (`MFCreateVirtualCamera`) requires Windows 11.

---

## Install and Run

### Prebuilt Packages

Check [GitHub Releases](https://github.com/ZeroFormStudio/HyperClix/releases) for **v2** packages. The [release workflow](.github/workflows/release.yml) builds native **`x86_64`** and **`aarch64`** artifacts for both Linux (static minimal LGPL FFmpeg) and Windows (shared LGPL FFmpeg):

| OS | Architectures | Format | Target distributions / notes |
| :--- | :--- | :--- | :--- |
| **Linux** | `x86_64` (`amd64`), `aarch64` (`arm64`) | `.deb` | Debian / Ubuntu 24.04+ / Deepin 25+ |
| **Linux** | `x86_64`, `aarch64` | `.rpm` | Fedora / RHEL / openSUSE (`dnf` / `zypper`) |
| **Linux** | `x86_64`, `aarch64` | `.pkg.tar.zst` | Arch Linux / Manjaro / EndeavourOS / CachyOS (`pacman`) |
| **Linux** | `x86_64`, `aarch64` | `.tar.gz` | Portable tarball (manual `hyperclix-p2pd` setup if needed) |
| **Windows 10/11** | `x86_64`, `aarch64` | `.zip` | Portable bundle with `hyperclix.exe`, LGPL FFmpeg DLLs, and Explorer context menu package |

All Linux system packages (`.deb`, `.rpm`, `.pkg.tar.zst`) install the desktop binary, icon, and `hyperclix-p2pd` systemd/D-Bus/Polkit/NetworkManager files automatically.

**Debian / Ubuntu 24.04+ / Deepin 25+ (`.deb`)**

```sh
sudo apt install ./hyperclix_*_amd64.deb   # or _arm64.deb
hyperclix
```

**Fedora / RHEL / openSUSE (`.rpm`)**

```sh
sudo dnf install ./hyperclix-*.x86_64.rpm   # or .aarch64.rpm
hyperclix
```

**Arch Linux / Manjaro / EndeavourOS / CachyOS (`.pkg.tar.zst`)**

```sh
sudo pacman -U ./hyperclix-*-x86_64.pkg.tar.zst   # or -aarch64.pkg.tar.zst
hyperclix
```

**Linux portable tarball (`.tar.gz`)**

Extract the archive and run:

```sh
./bin/hyperclix
```

Pass `--background` to start directly in the system tray. LAN and BLE connections work without installing any system service; for concurrent Wi-Fi Direct on Linux, install `hyperclix-p2pd` as shown below.

**Windows 10/11 portable bundle (`.zip`)**

Extract the archive matching your architecture (`windows-x86_64` or `windows-aarch64`) and run `hyperclix.exe`. To register the optional Explorer "Send to" context menu, run the included `context-menu.ps1` script in PowerShell.

### Build from Source

Both platforms require stable Rust ([1.95 or newer](Cargo.toml)), a C compiler, Clang / `libclang`, the Protobuf compiler (`protoc`), and FFmpeg development libraries. Run commands from the repository root.

#### Linux (Ubuntu 24.04 example)

```sh
sudo apt update
sudo apt install build-essential clang libclang-dev pkg-config protobuf-compiler \
  libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libswresample-dev \
  libfontconfig1-dev libfreetype-dev libpipewire-0.3-dev libva-dev libxcb1-dev \
  libxkbcommon-dev libxkbcommon-x11-dev
cargo build --locked --release -p hyperclix-app -p hyperclix-p2pd
./target/release/hyperclix-app
```

> [!TIP]
> To install `hyperclix-p2pd` manually (from source or the `.tar.gz` `p2pd/` directory) for Linux Wi-Fi Direct:
>
> ```sh
> sudo install -Dm0755 target/release/hyperclix-p2pd /usr/libexec/hyperclix-p2pd
> sudo install -Dm0644 packaging/p2pd/hyperclix-p2pd.service /usr/lib/systemd/system/hyperclix-p2pd.service
> sudo install -Dm0644 packaging/p2pd/hyperclix-p2p.sysusers.conf /usr/lib/sysusers.d/hyperclix-p2p.conf
> sudo install -Dm0644 packaging/p2pd/90-hyperclix-unmanaged.conf /usr/lib/NetworkManager/conf.d/90-hyperclix-unmanaged.conf
> sudo install -Dm0644 packaging/p2pd/xyz.zeroform.HyperClix.P2P.conf /usr/share/dbus-1/system.d/xyz.zeroform.HyperClix.P2P.conf
> sudo install -Dm0644 packaging/p2pd/xyz.zeroform.HyperClix.P2P.service /usr/share/dbus-1/system-services/xyz.zeroform.HyperClix.P2P.service
> sudo install -Dm0644 packaging/p2pd/xyz.zeroform.hyperclix.policy /usr/share/polkit-1/actions/xyz.zeroform.hyperclix.policy
> sudo install -Dm0644 packaging/p2pd/50-xyz.zeroform.hyperclix.rules /usr/share/polkit-1/rules.d/50-xyz.zeroform.hyperclix.rules
> sudo systemd-sysusers
> sudo systemctl daemon-reload
> sudo systemctl reload dbus NetworkManager
> ```
>
> Static FFmpeg release builds use `--features static-ffmpeg` (see [.github/workflows/release.yml](.github/workflows/release.yml)).

#### Windows 10/11 (MSVC)

Install Visual Studio Build Tools with the **Desktop development with C++** workload and the Windows SDK, LLVM (`libclang`), and `protoc` (on `PATH`). This PowerShell example assumes LLVM is in its default location and an FFmpeg development build (`include`, `lib`, `bin`) is unpacked at `C:\ffmpeg`:

```powershell
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:FFMPEG_DIR = "C:\ffmpeg"
$env:Path = "$env:FFMPEG_DIR\bin;$env:Path"
cargo build --locked --release -p hyperclix-app
.\target\release\hyperclix-app.exe
```

> [!TIP]
> On Windows 11, to enable the optional `MFCreateVirtualCamera` source DLL from source, build `hyperclix_vcam` and register it once from an elevated 64-bit PowerShell prompt (see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#windows-audio-and-camera) for details):
>
> ```powershell
> cargo build --locked --release -p hyperclix-app --example hyperclix_vcam
> .\packaging\windows\camera.ps1 -DllPath .\target\release\examples\hyperclix_vcam.dll
> ```

---

## Connect Your Phone

1. On first launch, review and accept the EULA, then complete the setup wizard: select your active **LAN Interface** (and optionally a **Wi-Fi Direct Adapter** if you plan to use Wi-Fi Direct).
2. Choose your Xiaomi account region and device type. **PC (4)** supports Wi-Fi Direct. If the selected adapter cannot run Wi-Fi Direct concurrently, choose **OTHER_PC (21)** and connect both devices to the same LAN. You can optionally enter a **Device Identity Seed** (or generate one) to reuse the same device identity across dual-boot OSes or reinstalls. On your phone, open **Settings → Xiaomi Account → Scan** and scan the QR code displayed on your computer, then finish the environment check.
3. Make sure your computer and phone are on the same local network (or within Bluetooth range). In **Overview**, click **Scan**, select your phone, and connect.
4. Click **Start Mirroring** to control the phone screen, or open standalone apps from **Screen & Apps**.

To switch device types later, disconnect all devices and select the new type in **Settings**. Scan the new QR code to register it. Your saved adapter selections are preserved.

Mirroring offers lossless 48 kHz LPCM and AAC. Your phone selects the codec. Set `HYPERCLIX_MIRROR_LPCM=0` before launching HyperClix to request AAC only.

If scanning does not find your phone, check the selected adapter under **Overview → Network options** or **Settings**. Disconnect all devices before switching network adapters.

---

## Community and Contact

- **Discussions & Q&A**: [GitHub Discussions](https://github.com/ZeroFormStudio/HyperClix/discussions) or the Chinese user QQ group `1125603255`.
- **Bug Reports**: [GitHub Issues](https://github.com/ZeroFormStudio/HyperClix/issues) — please include your desktop OS, phone model, HyperOS/Android version, account region, and connection type (LAN / BLE / Wi-Fi Direct). Feedback from Global and EEA users is welcome.
- **Email**: [contact@zeroform.xyz](mailto:contact@zeroform.xyz) (project and rights-holder inquiries).

---

## Data and Log Paths

| Purpose | Linux default | Windows default |
| :--- | :--- | :--- |
| App settings | `~/.config/hyperclix/config.json` | `%APPDATA%\zeroform\hyperclix\config\config.json` |
| Account credentials & device certificates | `~/.local/share/hyperclix/account/` | `%APPDATA%\zeroform\hyperclix\data\account\` |
| Received files | `~/.local/share/hyperclix/received/` | `%APPDATA%\zeroform\hyperclix\data\received\` |
| Clipboard cache | `~/.cache/hyperclix/clipboard/` | `%LOCALAPPDATA%\zeroform\hyperclix\cache\clipboard\` |
| Logs | `~/.local/state/hyperclix/logs/` | `%LOCALAPPDATA%\zeroform\hyperclix\data\logs\` |

Linux respects XDG Base Directory environment variables (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`). You can change the received files folder in **Settings** and adjust the log capture level or open the log directory in **Logs**. Logs rotate daily, retaining up to 7 files. Scrub sensitive details before attaching logs to bug reports, and **never** share your `account/` directory.

---

## Disclaimer & Legal Notice

> [!IMPORTANT]
> On first launch, HyperClix requires you to read and accept the End-User License Agreement (EULA) and disclaimer before proceeding. Building, distributing, or using this project's source code or binaries indicates that you understand and agree to these terms.

1. **Non-Affiliation & Trademarks** — HyperClix is an independent third-party open-source project and is not affiliated with, endorsed by, sponsored by, or authorized by Xiaomi Inc. or its affiliates. Trademarks such as Xiaomi, HyperOS, MIUI, MiShare, and Lyra belong to their respective owners and are used solely to describe interoperability. This repository contains no vendor proprietary binaries, closed-source libraries, official application assets, private keys, or copyrighted upstream code.
2. **Lawful Personal Use** — Connect only devices you legally own or are explicitly authorized to use, and comply with applicable laws and third-party terms of service. Do not use this software for unauthorized access, bypassing security controls, commercial impersonation, or automated abuse.
3. **Privacy & Account Risk** — QR sign-in connects directly to Xiaomi's official authentication endpoints; credentials and device certificates stay on your computer with restricted file permissions. Screen, file, clipboard, camera, and call data travel directly between local devices with no HyperClix cloud relay. Signing in through a third-party client may trigger upstream account risk checks; you assume any resulting risk.
4. **No Warranty** — The software is provided **"AS-IS"** without warranty of any kind. Phone OS updates or upstream protocol changes may affect compatibility at any time.
5. **Rights-Holder Notice** — If any trademark or copyright holder believes content in this repository infringes their rights, please open an issue or email [contact@zeroform.xyz](mailto:contact@zeroform.xyz); verified requests will be addressed promptly.

---

## Acknowledgements

HyperClix is built with the help of contributors, researchers, packagers, testers, and the open-source ecosystem:

### Contributors & Community

- **[@xiahaor](https://github.com/xiahaor)** (`qianxia-kindmita`) — Concurrent Wi-Fi Direct (`__p2pcl`) for single-managed radios ([#21](https://github.com/ZeroFormStudio/HyperClix/pull/21)), lossless 48 kHz LPCM mirror audio and stereo `f32` pipeline ([#22](https://github.com/ZeroFormStudio/HyperClix/pull/22)), mouse wheel scroll normalization ([#23](https://github.com/ZeroFormStudio/HyperClix/pull/23)), and 60 fps `wfd_video_formats` negotiation ([#24](https://github.com/ZeroFormStudio/HyperClix/pull/24)).
- **[@TangentCH](https://github.com/TangentCH)** — Deferring GPUI initialization on idle Windows tray startup ([#32](https://github.com/ZeroFormStudio/HyperClix/pull/32)).
- **[@goodeesh](https://github.com/goodeesh)** (Adrian Sanchez Chiner) — Global ROM / POCO F8 Ultra (HyperOS 4) interoperability testing and fixes for multi-NIC RTP/RTCP binding and clipboard publishing ([#4](https://github.com/ZeroFormStudio/HyperClix/pull/4)).
- **[@storm-1614](https://github.com/storm-1614)** — Probing the wireless hotspot gateway when BLE advertises only a LAN port ([#7](https://github.com/ZeroFormStudio/HyperClix/pull/7)).
- **[@SkyShadowHero](https://github.com/SkyShadowHero)** — Opt-in Wayland background blur contribution in HyperClix v1 ([#1](https://github.com/ZeroFormStudio/HyperClix/pull/1)).
- **@MYHealer** — Open-source audio receiver protocol research and reference that helped enable phone-to-PC Audio Handoff.
- **[@Nixie24](https://github.com/Nixie24)** — Maintaining the community Arch Linux AUR packages (`hyperclix` and `hyperclix-bin`).
- **Testers & users** — Everyone reporting compatibility feedback, logs, and suggestions across Linux distributions, Windows 10/11, and CN / Global / EEA HyperOS devices.

### Open-Source Projects

- **[GPUI](https://gpui.rs)** & `gpui-platform` (Zed Industries) — GPU-accelerated native desktop UI framework.
- **[gpui-component](https://github.com/longbridge/gpui-component)** & `gpui-kit-assets` (Longbridge) — Desktop UI components and icon kit.
- **[Lucide Icons](https://lucide.dev)** — UI iconography.
- **[FFmpeg](https://ffmpeg.org)** & `ffmpeg-next` — H.264 / HEVC / AAC decoding, scaling, and resampling (VA-API / D3D11VA).
- **[KCP](https://github.com/skywind3000/kcp)** (`skywind3000` / Lin Wei) — Fast and reliable ARQ transport protocol (vendored MIT implementation).
- **[Tokio](https://tokio.rs)**, **Hyper**, **Reqwest**, **Prost**, and **hickory-proto** — Async runtime, HTTP, Protobuf, and mDNS networking.
- **[RustCrypto](https://github.com/RustCrypto)**, **[rustls](https://github.com/rustls/rustls)**, and **zeroize** — Pure-Rust cryptography and TLS.
- **Platform & desktop crates** — `pipewire`, `ksni`, `zbus`, `wl-clipboard-rs`, and `rtnetlink` / `netlink-sys` / `netlink-packet-core` (Linux); `windows-rs` (Windows); `netdev`, `auto-launch`, `open`, and `directories` (cross-platform).
- **[nFPM](https://nfpm.goreleaser.com)** & **[git-cliff](https://git-cliff.org)** — Release packaging and changelog automation.

---

## License

HyperClix is distributed under the [MIT License](LICENSE).

- The vendored KCP implementation retains its [original MIT license](crates/hyperclix-core/vendor/kcp/LICENSE).
- Prebuilt Linux release binaries statically link a minimal **LGPL-2.1** build of FFmpeg (`--disable-gpl --disable-nonfree`).
- Additional third-party notices (GPUI, gpui-component, Lucide Icons, RustCrypto, etc.) can be viewed in-app under **About → Third-Party Licenses**.
