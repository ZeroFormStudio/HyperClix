# HyperClix Engineering Rules (Permanent)

## 1. Use Mature Crates — Never Reinvent Wheels
- Prefer well-maintained Rust crates over hand-written parsers, protocol boilerplate, or state machines:
  - Path/env expansion: `shellexpand`
  - XDG base/user directories: `directories` (centralized in `hyperclix_ipc::paths`)
  - Opening files, directories, and URLs: `open` (or `tauri-plugin-opener` in UI commands)
  - `file://` URI encoding: `url`
  - Desktop notifications: `notify-rust` (`zbus` backend)
  - Systemd user unit control: pure `zbus` (`org.freedesktop.systemd1`)
- Before adding custom code for standard OS/desktop functionality, check `Cargo.toml` / `Cargo.lock` and crates.io first.

## 2. Never Shell Out with `Command::new(...)` for Desktop/System Utilities
- **Forbidden**: spawning external utilities via `std::process::Command` or `tokio::process::Command` such as `xdg-open`, `notify-send`, `systemctl`, `wl-copy`, `xclip`, `ip`, `nmcli`, etc. Always use the corresponding Rust crate or native D-Bus/netlink API.
- **Only exceptions**: launching HyperClix's own companion binaries (`hyperclixd`, `hyperclix-ui`, `hyperclix-p2pd`) or low-level Wi-Fi/driver daemons that have no pure-Rust replacement (`wpa_supplicant`, `iw` inside the isolated `hyperclix-p2pd` helper).

## 3. Single Source of Truth & Anti-Bloat
- Shared XDG paths (`hyperclix_ipc::paths`), daemon-facing settings (`hyperclix_ipc::DaemonSettings`), and tracing initialization (`hyperclix_ipc::logging`) live **once** in `hyperclix-ipc` and are reused by `hyperclix-core`, `hyperclixd`, and `hyperclix-ui`. Never copy-paste infrastructure across crates.
- Sync daemon settings atomically via a single typed DTO (`ApplySettings`), not per-field D-Bus setters or ad-hoc `serde_json::Value` parsing.
- Keep functions flat and concise (avoid deeply nested monolithic functions, dead wrappers, and `#[allow(...)]` lint suppressions).
- **No speculative defensive hardening**: Do NOT add defensive code, extra guards, fallback layers, or complex mitigations for rare or extremely low-probability edge cases. Validate once at entry/privileged boundaries rather than repeatedly inside internal call chains.
- Keep all Rust backend logs/errors in English; put all user-facing strings in `ui/src/locales/*.json` with full key parity.

## 4. Network Interface Binding (`SO_BINDTODEVICE`) & Persistence
- **Mandatory**: Every LAN or Wi-Fi Direct UDP/TCP socket in `hyperclix-core` and `hyperclix-media` MUST go through `hyperclix_media::net` (`bind_udp`, `bind_tcp_listener`, `connect_tcp`, `bind_device`) so Linux `SO_BINDTODEVICE` pins traffic to the physical/P2P interface and bypasses TUN proxy policy routing (`ip rule` / `tun0`).
- **Forbidden**: Calling raw `tokio::net::UdpSocket::bind((local_ip, ..))`, `tokio::net::TcpListener::bind((local_ip, ..))`, or `TcpSocket::connect` for LAN/P2P peers without `hyperclix_media::net`. (Only localhost `127.0.0.1` sockets and receive-only wildcard sockets are exempt.)
- Persist the user's chosen LAN NIC by interface name (`preferred_lan_iface`) and resolve its current IPv4 dynamically so DHCP IP rotation never breaks connectivity.

## 5. Clean-Room Comments & Documentation
- **Forbidden**: Including reverse-engineered or decompiled details in code comments, docstrings, error messages, commit messages, or repository docs — such as vendor proprietary class/method/symbol names, JNI/binary names, disassembly offsets, or APK/SO filenames.
- Describe only wire-level protocol semantics, open standards (e.g. RFC 3550, MPEG-TS, WFD RTSP/RTP, AES-128-ECB, D-Bus), and HyperClix's own architecture and behavior.
