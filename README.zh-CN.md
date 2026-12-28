# HyperClix

[English](README.md) | **简体中文**

第三方开源 Linux 跨设备互联客户端（兼容小米澎湃互联 / Lyra 协议），后端守护进程与协议栈使用 **Rust** 构建，桌面前端采用 **Tauri 2 + React 19 + TypeScript + Tailwind CSS v4**，音视频解码支持 **FFmpeg VA-API 硬件加速**与 **WebGL2 NV12/YUV420P 着色器渲染**。

> [!NOTE]
> 本项目为独立开源实现，与小米集团无官方关联，仍处于积极开发阶段。
> 目前主要在国行 ROM / 中国区小米账号环境下实测，欢迎 Global / EEA 国际版用户测试并反馈区域兼容性问题！

<p align="center">
  <img src="docs/screenshots/screen-and-apps.jpg" alt="HyperClix Linux 桌面投屏与独立应用窗口" width="100%" />
  <br />
  <em>Linux 桌面上的手机主屏镜像与独立应用窗口</em>
</p>

---

## 核心功能

| 模块 | 说明 |
| :--- | :--- |
| **局域网发现与认证** | `mdns-sd` 发现、同账号扫码登录与多 Profile 证书认证（`PC` / `OTHER_PC`）、KCP 加密信道 |
| **蓝牙无配对 & BLE → LAN** | 无特权 Linux `AF_BLUETOOTH` L2CAP ATT 直连（零配对弹窗），支持由 BLE 直接升链至局域网或 Wi-Fi Direct |
| **并发 Wi-Fi Direct 直连** | 通过 `hyperclix-p2pd` 创建独立虚拟接口 `hcp2p0..7` 以 GC 模式入组，**不中断宿主机 Wi-Fi 与正常上网**，支持自动降级回 LAN |
| **小米互传（MiShare）** | 双向文件收发（MiExpress TCP + AES-128-GCM），支持 LAN 与 Wi-Fi Direct |
| **妙享桌面 & 独立应用窗口** | H.264/HEVC VA-API 硬件解码（支持设置页一键切换软解）+ WebGL2 零拷贝 YUV 渲染、键鼠与中文 IME 输入、文件拖入、本机独立投屏音量（默认静音）、独立 App 窗口自由拖拽调整画布尺寸（保持手机原生 DPI） |
| **跨设备剪贴板** | `hyperclixd` 后台双向同步（文本、HTML、图片、文件），自动适配 Wayland (`ext-data-control-v1` / `zwlr-data-control-v1`) 与 X11 / Ubuntu GNOME XWayland (`XFixes`) |
| **应用接力（App Relay）** | 监听手机当前接力状态，支持一键接力打开独立 App 窗口、浏览器 URL 与文档 |
| **跨设备通话** | 通过局域网在 Linux 接听、拒接、保持/恢复、麦克风静音、切回手机及直接拨打手机蜂窝电话；支持带「接听 / 拒接」按钮的桌面来电通知（`org.freedesktop.Notifications`）与基于 PipeWire 的全双工 16 kHz 语音通话（`DistAudio` WFD RTSP/RTP + AES-128-ECB） |
| **手机相机 & 虚拟摄像头** | 无线预览手机前后摄，支持原生 PipeWire 虚拟摄像头输出 |
| **后台守护与系统托盘** | `hyperclixd`（Session D-Bus + `OwnedFd` 原始码流 + `StatusNotifierItem` 托盘）+ `hyperclix-p2pd`（非 root 能力沙盒 + Polkit + `rtnetlink` + `dhcproto`），关闭主界面后释放 WebKit/GPU 内存并保持后台互联 |
| **现代桌面客户端** | Tauri 2 + React 19 + Tailwind v4 薄客户端，提供首次启动引导向导、多语言界面（`ui/src/locales/*.json`，支持社区翻译扩展）、深浅双色主题、可展开编辑的独立应用窗口尺寸记忆、统一实时 `daemon` + `ui` 日志查看与动态调级、版本校验与手动检查更新、配置持久化及独立 WebGL2 投屏/相机窗口 |

---

## 界面截图

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/file-transfer.jpg" alt="小米互传文件传输" />
      <br />
      <sub><strong>MiShare 文件互传</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/clipboard.jpg" alt="跨设备剪贴板同步" />
      <br />
      <sub><strong>跨设备剪贴板</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/phone-camera.jpg" alt="手机相机无线预览" />
      <br />
      <sub><strong>手机无线相机</strong></sub>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/screenshots/interconnectivity-card.jpg" alt="手机端原生识别互联 PC" width="260" />
      <br />
      <sub><strong>手机端原生互认</strong>（原生识别 Linux 互联 PC）</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/screenshots/clipboard-pasting.jpg" alt="手机端直接粘贴来自 Linux 的剪贴板内容" width="260" />
      <br />
      <sub><strong>跨端剪贴板粘贴</strong>（手机直接粘贴来自 Linux 的图片）</sub>
    </td>
  </tr>
</table>

---

## 架构概览（`xyz.zeroform.HyperClix`）

项目采用分层 Rust Workspace 与最小权限分离设计，主业务进程以普通用户权限运行：

- **`crates/hyperclix-proto`**：冻结的 `.proto`（`prost`）线协议与底层分帧定义（Lyra / Auth / Mirror / Camera / Calling / Clipboard / MiShare），零网络与媒体依赖。
- **`crates/hyperclix-media`**：`SO_BINDTODEVICE` 网卡绑定套接字工具、WFD RTSP/RTP 桥接、PipeWire 全双工通话音频（`call-audio` feature），以及可选的 `libav`（VA-API 硬件解码优先、零 `sws_scale` NV12/YUV420P 平面输出）/ ALSA / PipeWire 播放管线（`decode` feature）。
- **`crates/hyperclix-ipc`**：`xyz.zeroform.HyperClix` D-Bus 契约、DTO 与 `DaemonClient`（极轻依赖，供前端与工具共用）。
- **`crates/hyperclix-core`**：多账号身份与证书、网络传输（LAN KCP / 无配对 BLE L2CAP ATT / Wi-Fi Direct）、会话状态机与全部互联业务（含跨设备通话，不链接 FFmpeg / ALSA）。
- **`crates/hyperclixd`**（`systemd --user` 用户态守护进程）：
  - 声明 Session D-Bus 名称 `xyz.zeroform.HyperClix.Daemon`（`/xyz/zeroform/HyperClix/Daemon`），统一管理账号、会话、Wayland/X11 剪贴板桥接、跨设备通话与交互式来电桌面通知、系统托盘（`ksni` `StatusNotifierItem`）、互传、接力、统一日志推送与音视频会话（不链接 FFmpeg / ALSA / GTK / WebKit）。
  - 通过 Unix `socketpair` + D-Bus SCM_RIGHTS `OwnedFd` 向前端直传原始 MPEG-TS / H.264 / HEVC 压缩码流，前端关窗或崩溃自动回收通道；关闭主 UI 后守护进程与托盘继续驻留后台。
- **`crates/hyperclix-p2pd`**（System D-Bus 非 root 能力沙盒，按需激活、用完即退，零 `core` / OpenSSL / FFmpeg 依赖）：
  - 以专用无特权系统用户 `hyperclix-p2p` 运行，仅保留 `CAP_NET_ADMIN` + `CAP_NET_RAW`，并启用 `ProtectSystem=strict`、`ProtectHome=yes`、`NoNewPrivileges=yes`。
  - 使用 `rtnetlink`、`dhcproto` + `etherparse` 与独立私有 `wpa_supplicant` 仅管理 `hcp2p0..7`，受 Polkit（`xyz.zeroform.hyperclix.p2p.join`）鉴权，监听 `NameOwnerChanged` 断联自动回收，保持宿主机主无线网卡、默认路由与 DNS 独立。
  - 同时内置 `--stdio` 回退模式：源码开发未安装系统服务时，自动回退 `pkexec hyperclix-p2pd --stdio`。
- **`crates/hyperclix-ui` + `ui/`**：Tauri 2 + React 19 + TypeScript + Tailwind CSS v4 桌面薄客户端（Application ID：`xyz.zeroform.HyperClix`），内置 `127.0.0.1` 鉴权二进制 WebSocket 帧泵与 WebGL2 NV12/YUV420P 渲染器。
- **`packaging/`**：systemd / D-Bus / Polkit / NetworkManager 托管排除配置与安装卸载脚本。

---

## 环境要求

支持 **Wayland 与 X11 Linux 桌面**（KDE Plasma、GNOME / Ubuntu、Sway、Hyprland、XFCE 等；剪贴板优先使用 Wayland `ext-data-control-v1` / `zwlr-data-control-v1`，在 X11 与 Ubuntu GNOME Wayland 下自动回退至 X11/XWayland `XFixes`；文件选择弹窗使用 `xdg-desktop-portal`）。

### 构建依赖

- **Rust**：`1.100+`（见 [rust-toolchain.toml](rust-toolchain.toml)）
- **Node.js & pnpm**：Node `24+`、`pnpm`（用于构建 `ui/` 前端资源）
- **工具链**：C 编译器、`pkg-config`、`libclang`、`protoc`（Protobuf 编译器）
- **系统开发库**：
  - OpenSSL（`libssl` / `libcrypto`）
  - FFmpeg 9 开发库（`libavcodec`、`libavformat`、`libavutil`、`libswscale`、`libswresample`）
  - ALSA 开发库（`libasound`）
  - PipeWire 开发库（`libpipewire-0.3`）
  - Tauri 2 Linux 运行库：`webkit2gtk-4.1`、`gtk3`、`librsvg`

### 运行时依赖

- **蓝牙发现**：BlueZ（`bluetoothd`）
- **并发 Wi-Fi Direct**：`iw`、`wpa_supplicant`、`wpa_cli`（开发模式未安装系统服务时需 `pkexec`）
- **硬件视频解码（推荐）**：VA-API 驱动（AMD/Intel 核显或 Mesa VA-API，不可用时自动回退软件解码）
- **虚拟摄像头与通话音频（可选）**：PipeWire（原生 `Video/Source` 虚拟摄像头节点，无需加载内核模块；同时提供跨设备通话全双工扬声器/麦克风音频）

---

## 构建、安装与运行

### 1. 编译前端与发布版本

```sh
pnpm --dir ui install
pnpm --dir ui build
cargo build --workspace --release
```

### 2. 安装系统沙盒服务（推荐，免重复提权弹窗）

```sh
sudo ./packaging/install.sh
systemctl --user daemon-reload
systemctl --user enable --now hyperclixd.service
```

卸载：

```sh
sudo ./packaging/uninstall.sh
```

### 3. 源码直接运行（无需安装，自动回退 `--stdio`）

```sh
./run.sh
```

### Arch Linux（AUR）

由 [@Nixie24](https://github.com/Nixie24/hyperclix-aur) 维护的社区包：

- [`hyperclix`](https://aur.archlinux.org/packages/hyperclix) — 从源码构建
- [`hyperclix-bin`](https://aur.archlinux.org/packages/hyperclix-bin) — 预编译二进制包

```sh
# 源码构建
yay -S hyperclix

# 或安装预编译版本
yay -S hyperclix-bin
```

仓库内同时提供 `PKGBUILD` 模板（正式版 `packaging/aur/hyperclix/` 与开发版 `packaging/aur/hyperclix-git/`）。

### Flatpak

预编译的 `x86_64` 与 `aarch64` `.flatpak` 安装包随版本发布在 [GitHub Releases](https://github.com/ZeroFormStudio/HyperClix/releases)（独立打包配置维护在 [ZeroFormStudio/HyperClix-flatpak](https://github.com/ZeroFormStudio/HyperClix-flatpak)）：

```sh
flatpak install --user hyperclix-*-linux-*.flatpak
flatpak run xyz.zeroform.HyperClix
```

### 故障排查：NVIDIA 驱动下窗口不可见或闪烁

在 NVIDIA 闭源驱动上，WebKitGTK 透明窗口可能合成失败（`Failed to create GBM buffer ... Invalid argument`；窗口完全透明不可见或闪烁）。HyperClix 在 X11 会话已自动使用不透明主窗口；Wayland 会话可通过以下方式关闭半透明外壳：

```sh
HYPERCLIX_OPAQUE_WINDOW=1 ./run.sh
# Flatpak：
flatpak run --env=HYPERCLIX_OPAQUE_WINDOW=1 xyz.zeroform.HyperClix
```

---

## 交流与联系

- **中文用户交流群（QQ）**：`1125603255`
- **功能讨论与国际社区（GitHub Discussions）**：[ZeroFormStudio/HyperClix Discussions](https://github.com/ZeroFormStudio/HyperClix/discussions)
- **问题反馈（GitHub Issues）**：[ZeroFormStudio/HyperClix Issues](https://github.com/ZeroFormStudio/HyperClix/issues)
- **联系邮箱**：[contact@zeroform.xyz](mailto:contact@zeroform.xyz)（项目沟通与权利人通知）

---

## 数据与日志路径

遵循 XDG Base Directory 规范（由 `directories` 解析）：

| 用途 | 默认路径 | 环境变量覆盖 |
| :--- | :--- | :--- |
| 应用配置（主题、设备名、自动化偏好、应用窗口记忆） | `~/.config/hyperclix/config.json` | `$XDG_CONFIG_HOME/hyperclix/config.json` |
| 多账号凭证与设备证书 | `~/.local/share/hyperclix/accounts/` | `$XDG_DATA_HOME/hyperclix/accounts/` |
| 接收文件 | `~/.local/share/hyperclix/received/` | `$XDG_DATA_HOME/hyperclix/received/` |
| 剪贴板缓存 | `~/.cache/hyperclix/clipboard/` | `$XDG_CACHE_HOME/hyperclix/` |
| 统一结构化运行日志（`app-*.log`、`ui-*.log`） | `~/.local/state/hyperclix/logs/` | `$XDG_STATE_HOME/hyperclix/logs/` |

可在客户端「**日志**」页面实时切换采集等级（`ERROR` / `WARN` / `INFO` / `DEBUG` / `TRACE`），也可通过环境变量指定启动级别：

```sh
HYPERCLIX_LOG=debug ./run.sh
```

---

## 免责声明与法律声明 / Disclaimer & Legal Notice

> [!IMPORTANT]
> **使用本软件前，客户端将强制要求您阅读并签署最终用户许可协议（EULA）；继续构建、分发或使用本项目的源码及产物即表示您理解并同意以下条款。**

1. **无官方关联与商标声明（Non-Affiliation & Trademarks）**
   - HyperClix 为完全独立的第三方开源软件项目，**与小米科技有限责任公司（Xiaomi Inc.）及其任何关联公司均无隶属、合作、授权、赞助或背书关系**。
   - 本仓库文档或代码中提及的 “Xiaomi”、“小米”、“HyperOS / 澎湃互联”、“MIUI”、“MiShare”、“Lyra” 等产品名称与注册商标均为其各自权利人的合法财产，此处仅作互操作性说明之用。
   - 本仓库**不包含**任何厂商专有二进制文件、闭源动态库、官方应用资源、私钥或受版权保护的原始代码；全部实现均为面向跨平台互操作的独立原创开源代码。

2. **使用目的与合规义务（Lawful & Personal Interoperability Use）**
   - 本项目旨在研究 Linux 与移动设备间的跨端互操作技术，仅限用户在**自己合法拥有或已获得明确授权的个人设备**之间使用。
   - 严禁将本项目用于未经授权访问他人设备、绕过安全限制、商业化冒充官方客户端、恶意爬虫/自动化滥用，或任何违反您所在国家/地区法律法规及设备厂商服务条款的用途。

3. **账号认证与数据隐私（Account & Privacy Notice）**
   - HyperClix **不设任何第三方云端中转服务器**。扫码认证由用户主动发起并直接与官方认证接口通信，产生的本地凭据与证书仅以受限权限存储于本机用户目录；局域网、蓝牙及 Wi-Fi Direct 传输均在本地设备间直连完成。
   - 使用第三方客户端登录账号可能触发官方风控或违反部分服务条款，由此产生的一切账号限制、认证失效或兼容性问题由用户自行评估并承担责任。

4. **无担保与免责条款（No Warranty / Limitation of Liability）**
   - 本软件按“现状”（**AS-IS**）提供，不附带任何明示或默示的担保，包括但不限于适销性、特定用途适用性、持续可用性及不侵权担保。上游系统更新或协议变更可能导致部分或全部功能随时失效。
   - 在适用法律允许的最大范围内，项目作者及贡献者不对因使用或无法使用本软件而产生的任何直接、间接、偶然、特殊或后果性损害（包括但不限于数据丢失、系统异常、网络中断或账号问题）承担任何责任。

5. **权利人通知（Takedown / Rights-Holder Contact）**
   - 如任何商标、著作权或相关权利人认为本仓库中的任何内容侵犯了您的合法权益，请通过 GitHub Issue 或邮件 [contact@zeroform.xyz](mailto:contact@zeroform.xyz) 与我们联系，我们将在核实后及时处理并移除相关内容。

---

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
