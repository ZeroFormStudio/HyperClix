# HyperClix

[English](README.md) | **简体中文**

HyperClix 是一款兼容小米澎湃互联（HyperConnect / Lyra）协议的开源桌面客户端，支持 **Linux 和 Windows 10/11**。你可以在电脑上操控手机、用独立窗口打开手机应用，也可以在设备之间互传文件、同步剪贴板、无线预览手机相机或接力网页与文档。

HyperClix v2 使用 **Rust** 从零重写为单进程原生桌面应用：界面基于 **GPUI** 与 **gpui-component**，网络与认证基于 **Tokio** 和 **RustCrypto / rustls**，H.264 / HEVC 视频解码基于 **FFmpeg**（Linux 使用 **VA-API**，Windows 使用 **D3D11VA**，不可用时自动回退到软件解码）。

> [!NOTE]
> - HyperClix 是独立的第三方开源项目，与小米集团无官方关联。
> - `main` 分支为 **HyperClix V2**。原基于 Tauri 的 Linux 旧版本已归档至 [`v1` 分支](https://github.com/ZeroFormStudio/HyperClix/tree/v1)。由于 V2 的账号目录由 `accounts/` 变更为 `account/`，从 V1 升级需重新扫码登录。
> - 目前主要在国行 ROM / 中国区小米账号下实测，欢迎 Global / EEA 国际版用户测试并反馈兼容性。

<p align="center">
  <img src="docs/screenshots/overview.png" alt="HyperClix 总览页显示已通过局域网连接的手机和常用功能入口" width="100%" />
  <br />
  <em>在「总览」查看设备连接状态，开启投屏、应用接力、文件互传、剪贴板同步或跨设备通话。</em>
</p>

---

## 核心功能与平台支持

| 功能 | 说明 | Linux | Windows 10/11 |
| :--- | :--- | :---: | :---: |
| **设备发现与认证** | 扫码登录与手机相同的小米账号（支持 CN / Global / EEA / RU / IN / US），通过局域网（mDNS）或无配对低功耗蓝牙（BLE）发现设备，支持启动时自动重连。 | ✅ | ✅ |
| **并发 Wi-Fi Direct** | 可从蓝牙或局域网切换到直连，**不中断宿主机原有 Wi-Fi 与上网**（Linux 通过沙盒 `hyperclix-p2pd` 以 GC 模式入组；Windows 使用原生 WinRT Autonomous GO）。 | ✅ | ✅ |
| **妙享桌面与独立应用窗口** | 键鼠操控手机，支持中文 IME 输入与文件拖放；可同时打开手机桌面和多个独立应用窗口，并为每个应用记住窗口尺寸。 | ✅ | ✅ |
| **小米互传（MiShare）** | 将文件拖入窗口发送到手机，或从手机分享菜单发送到电脑；收到文件后可直接从桌面通知打开文件或所在目录。 | ✅ | ✅ |
| **跨设备剪贴板** | 双向同步文本、HTML、图片和文件；可按设备开关同步，也可手动发送文本或从本次会话记录中复制与重发。 | ✅ *（Wayland 自动；X11 手动）* | ✅ |
| **应用接力（App Relay）** | 在电脑上以独立窗口继续使用手机当前应用，或用本机浏览器和办公软件接力打开手机上的网页与文档。 | ✅ | ✅ |
| **手机相机与虚拟摄像头** | 在独立窗口中无线预览前置或后置镜头；Linux 下支持通过 PipeWire `Video/Source` 输出为系统虚拟摄像头。 | ✅ | ✅ 预览 *（虚拟摄像头开发中）* |
| **跨设备通话** | 在 Linux 上通过局域网与桌面通知接听或拒接手机来电，支持静音、保持、恢复和切回手机（需先在手机端开启通信共享 / 跨设备通话）。 | ✅ | 🚧 *（WASAPI 音频开发中）* |
| **桌面集成** | 关闭主窗口后驻留系统托盘保持连接，支持开机登录时以 `--background` 静默启动、浅色/深色主题、中英文界面与实时日志查看。 | ✅ | ✅ |

---

## 界面截图

<table>
  <tr>
    <td align="center" width="61%">
      <img src="docs/screenshots/screen-mirroring.png" alt="Linux 桌面上的 HyperClix 主窗口和小米 14 投屏窗口" width="100%" />
      <br />
      <sub><strong>妙享桌面</strong> · 在电脑上查看手机屏幕</sub>
    </td>
    <td align="center" width="39%">
      <img src="docs/screenshots/screen-and-apps.png" alt="手机投屏窗口与独立笔记窗口并排显示，手机提示正在从电脑粘贴" width="100%" />
      <br />
      <sub><strong>独立应用窗口</strong> · 跨设备粘贴</sub>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/file-transfer.png" alt="手机通过小米互传发送文件，电脑弹出接收通知" width="100%" />
      <br />
      <sub><strong>小米互传</strong></sub>
    </td>
    <td align="center" width="34%">
      <img src="docs/screenshots/clipboard.png" alt="剪贴板页面中的设备同步开关、发送目标和会话记录" width="100%" />
      <br />
      <sub><strong>跨设备剪贴板</strong></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/phone-camera.png" alt="手机相机在电脑上实时预览桌面上的黄色毛绒玩具" width="100%" />
      <br />
      <sub><strong>手机相机预览</strong></sub>
    </td>
  </tr>
</table>

---

## 架构概览

HyperClix v2 采用 4 个 crate 组成的纯 Rust Workspace，彻底移除 WebView、GTK、OpenSSL 及内部 IPC / WebSocket 中转层：

- **`crates/hyperclix-proto`**：线协议 Protobuf 定义（`prost`）、分帧与 AEAD 加密，零操作系统依赖。
- **`crates/hyperclix-core`**：账号认证与 P-256 证书、mDNS / BLE / KCP / Wi-Fi Direct 传输层、会话引擎与全部互联业务，通过编译期 `sys/{linux,windows}` 分发平台后端。
- **`crates/hyperclix-app`**：单进程原生 GPUI 桌面应用，进程内直接整合应用状态、WFD / FFmpeg / PipeWire 媒体管线、系统托盘/剪贴板/通知以及 GPU 投屏与相机窗口。
- **`crates/hyperclix-p2pd`** *（仅 Linux）*：按需激活、无活跃租约自动退出的非 root 沙盒 System D-Bus 服务（`xyz.zeroform.HyperClix.P2P`），通过 `rtnetlink` 与独立私有 `wpa_supplicant` 仅管理 `hcp2p*` 虚拟接口，不触碰宿主机主无线网卡、默认路由与 DNS。

完整架构设计与模块边界见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

---

## 环境要求

- **手机**：支持并开启**小米澎湃互联**的 Xiaomi / Redmi / POCO 机型（已适配至 HyperOS 3 / 4）。具体功能可用性取决于机型、系统版本与账号地区。
- **Linux（`x86_64` / `aarch64`）**：推荐使用 Wayland 与 PipeWire（Ubuntu 24.04+ / Deepin 25+、Fedora / RHEL、Arch Linux 或更新发行版）。
  - **蓝牙发现**：BlueZ（`bluetoothd`）。
  - **并发 Wi-Fi Direct**：需 `iw`、`wpa_supplicant`、`hyperclix-p2pd` 系统服务，以及支持多路 managed 并发的无线网卡与驱动。
  - **剪贴板自动同步**：需合成器支持 Wayland 数据控制协议（`ext-data-control-v1` / `zwlr-data-control-v1`）；在 X11 等不支持的环境下仍可手动发送文本并从会话记录复制。
  - **硬件视频解码（推荐）**：VA-API 驱动（`libva2`、`libva-drm2` 及 Intel / AMD Mesa VA-API），不可用时自动回退至 CPU 软件解码。
- **Windows 10/11（`x86_64` / `aarch64`）**：使用系统自带的 WinRT 蓝牙、WinRT Wi-Fi Direct、Win32 剪贴板与 Direct3D 11（`D3D11VA`）。Wi-Fi Direct 需要兼容的无线网卡与驱动（若开启了系统移动热点请先关闭）。

---

## 安装与运行

### 预编译包

前往 [GitHub Releases](https://github.com/ZeroFormStudio/HyperClix/releases) 下载 **v2** 版本。[发布流程](.github/workflows/release.yml)提供 Linux（静态链接最小化 LGPL FFmpeg）与 Windows（随包附带 LGPL 共享版 FFmpeg）的 **`x86_64`** 与 **`aarch64`** 原生预编译包：

| 操作系统 | 支持架构 | 安装包格式 | 适用发行版 / 说明 |
| :--- | :--- | :--- | :--- |
| **Linux** | `x86_64`（`amd64`）、`aarch64`（`arm64`） | `.deb` | Debian / Ubuntu 24.04+ / Deepin 25+ |
| **Linux** | `x86_64`、`aarch64` | `.rpm` | Fedora / RHEL / openSUSE（`dnf` / `zypper`） |
| **Linux** | `x86_64`、`aarch64` | `.pkg.tar.zst` | Arch Linux / Manjaro / EndeavourOS / CachyOS（`pacman`） |
| **Linux** | `x86_64`、`aarch64` | `.tar.gz` | 便携压缩包（如需并发直连可手动安装 `hyperclix-p2pd`） |
| **Windows 10/11** | `x86_64`、`aarch64` | `.zip` | 便携包，含 `hyperclix.exe`、LGPL FFmpeg DLL 与资源管理器右键菜单包 |

所有 Linux 系统包（`.deb`、`.rpm`、`.pkg.tar.zst`）都会自动部署主程序、图标以及 `hyperclix-p2pd` 所需的 systemd / D-Bus / Polkit / NetworkManager 配置。

**Debian / Ubuntu 24.04+ / Deepin 25+（`.deb`）**

```sh
sudo apt install ./hyperclix_*_amd64.deb   # 或 _arm64.deb
hyperclix
```

**Fedora / RHEL / openSUSE（`.rpm`）**

```sh
sudo dnf install ./hyperclix-*.x86_64.rpm   # 或 .aarch64.rpm
hyperclix
```

**Arch Linux / Manjaro / EndeavourOS / CachyOS（`.pkg.tar.zst`）**

```sh
sudo pacman -U ./hyperclix-*-x86_64.pkg.tar.zst   # 或 -aarch64.pkg.tar.zst
hyperclix
```

**Linux 便携压缩包（`.tar.gz`）**

解压后在目录内运行：

```sh
./bin/hyperclix
```

传入 `--background` 可直接驻留系统托盘静默启动。局域网与蓝牙连接无需安装额外服务；若需在 Linux 上使用并发 Wi-Fi Direct，请参考下方步骤安装 `hyperclix-p2pd` 系统服务。

**Windows 10/11 便携包（`.zip`）**

解压对应架构的压缩包（`windows-x86_64` 或 `windows-aarch64`）并运行 `hyperclix.exe`。如需启用资源管理器右键「发送到」菜单，可在 PowerShell 中运行包内的 `context-menu.ps1` 脚本。

### 从源码构建

两端均需 Rust stable（[最低版本 1.95](Cargo.toml)）、C 编译器、Clang / `libclang`、Protobuf 编译器 `protoc` 与 FFmpeg 开发库。以下命令均在仓库根目录执行。

#### Linux（以 Ubuntu 24.04 为例）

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
> 若从源码或 `.tar.gz`（其中配置位于 `p2pd/` 目录）手动安装 Linux Wi-Fi Direct 所需的 `hyperclix-p2pd` 系统服务，可执行：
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
> 如需静态链接 FFmpeg 构建，可参考 [.github/workflows/release.yml](.github/workflows/release.yml) 中的 `--features static-ffmpeg` 流程。

#### Windows 10/11（MSVC）

安装 Visual Studio Build Tools 的「使用 C++ 的桌面开发」工作负载与 Windows SDK、LLVM（`libclang`），并确保 `protoc` 在 `PATH` 中。以下 PowerShell 示例假设 LLVM 位于默认目录，且 FFmpeg 开发包（含 `include`、`lib`、`bin`）解压在 `C:\ffmpeg`：

```powershell
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:FFMPEG_DIR = "C:\ffmpeg"
$env:Path = "$env:FFMPEG_DIR\bin;$env:Path"
cargo build --locked --release -p hyperclix-app
.\target\release\hyperclix-app.exe
```

---

## 首次连接

1. 首次启动请阅读并同意 EULA，随后按向导完成基础设置：选择当前使用的**局域网网卡**（如需使用 Wi-Fi Direct，另选**Wi-Fi Direct 无线网卡**）。
2. 选择小米账号所在地区和本机设备类型。默认的 **PC (4)** 支持 Wi-Fi Direct。如果所选网卡不支持并发直连，建议选择 **OTHER_PC (21)**，让手机和电脑连接同一局域网。在手机端打开「**设置 → 小米账号 → 扫一扫**」扫描电脑上的二维码，并完成环境自检。
3. 确保电脑与手机处于同一局域网（或在蓝牙可发现范围内），在「**总览**」点击「**扫描设备**」，选择手机并连接。
4. 连接后点击「**开启投屏**」即可操控手机，也可前往「**投屏与应用**」以独立窗口打开单个手机应用。

如需切换设备类型，请先断开所有设备，在「**设置 → 本机设备类型**」中选择新类型并重新扫码。已保存的网卡选择会保留。

投屏优先提供 48 kHz 无损 LPCM，同时支持 AAC，实际音频格式由手机选择。如需仅使用 AAC，可在启动 HyperClix 前设置环境变量 `HYPERCLIX_MIRROR_LPCM=0`。

如果扫描不到手机，请在「**总览 → 网络选项**」或「**设置**」确认所选接口与手机在同一局域网；更换网卡前请先断开所有设备连接。

---

## 交流与联系

- **社区与交流**：前往 [GitHub Discussions](https://github.com/ZeroFormStudio/HyperClix/discussions) 交流功能与使用问题，或加入中文用户 QQ 群 `1125603255`。
- **问题反馈**：在 [GitHub Issues](https://github.com/ZeroFormStudio/HyperClix/issues) 提交缺陷报告时，请注明电脑系统、手机型号、HyperOS / Android 版本、账号地区和连接方式（局域网 / 蓝牙 / Wi-Fi Direct）。欢迎 Global / EEA 用户反馈兼容性。
- **联系邮箱**：[contact@zeroform.xyz](mailto:contact@zeroform.xyz)（项目沟通与权利人通知）。

---

## 数据与日志路径

| 用途 | Linux 默认路径 | Windows 默认路径 |
| :--- | :--- | :--- |
| 应用配置 | `~/.config/hyperclix/config.json` | `%APPDATA%\zeroform\hyperclix\config\config.json` |
| 账号凭据与设备证书 | `~/.local/share/hyperclix/account/` | `%APPDATA%\zeroform\hyperclix\data\account\` |
| 接收文件 | `~/.local/share/hyperclix/received/` | `%APPDATA%\zeroform\hyperclix\data\received\` |
| 剪贴板缓存 | `~/.cache/hyperclix/clipboard/` | `%LOCALAPPDATA%\zeroform\hyperclix\cache\clipboard\` |
| 运行日志 | `~/.local/state/hyperclix/logs/` | `%LOCALAPPDATA%\zeroform\hyperclix\data\logs\` |

Linux 遵循 XDG 环境变量（`XDG_CONFIG_HOME`、`XDG_DATA_HOME`、`XDG_CACHE_HOME`、`XDG_STATE_HOME`）。可在「**设置**」更改文件接收目录，在「**日志**」动态调整采集等级或打开日志目录。日志按天轮换，最多保留 7 个文件。提交日志前请移除敏感信息，切勿上传 `account/` 目录。

---

## 免责声明与法律声明

> [!IMPORTANT]
> 首次启动时，客户端会要求您阅读并同意《最终用户许可协议与免责声明》（EULA）后方可继续使用。构建、分发或使用本项目的源码及二进制产物，即表示您理解并同意以下条款。

1. **无官方关联与商标声明**：HyperClix 是完全独立的第三方开源项目，与小米科技有限责任公司（Xiaomi Inc.）及其关联公司无任何隶属、合作、授权、赞助或背书关系。小米、HyperOS / 澎湃互联、MIUI、MiShare 和 Lyra 等名称与商标归各自权利人所有，仅用于说明兼容性。本仓库不包含任何厂商专有二进制文件、闭源库、官方应用资源、私钥或受版权保护的上游代码。
2. **合法合规使用**：请仅在自己合法拥有或获明确授权的个人设备之间使用，遵守适用法律法规及相关服务条款，不得用于未经授权访问他人设备、绕过安全限制、商业冒充或自动化滥用。
3. **隐私与账号风险**：扫码登录直接连接小米官方认证接口，凭据与设备证书仅以受限权限保存在本机；投屏、文件、剪贴板、相机和通话数据均在本地设备之间直连传输，HyperClix 不设云端中转服务器。使用第三方客户端登录可能触发账号风控，相关风险由用户自行评估并承担。
4. **无担保条款**：软件按“现状”（**AS-IS**）提供，不附带任何明示或默示担保。手机系统升级或上游协议变更可能随时影响兼容性。
5. **权利人通知**：如任何商标或著作权权利人认为本仓库内容侵犯了您的合法权益，请通过 GitHub Issue 或邮件 [contact@zeroform.xyz](mailto:contact@zeroform.xyz) 联系我们，核实后将及时处理并移除相关内容。

---

## 许可证

HyperClix 基于 [MIT 许可证](LICENSE) 开源。

- 随项目分发的 KCP 实现保留其[原始 MIT 许可证](crates/hyperclix-core/vendor/kcp/LICENSE)。
- 预编译的 Linux 发行包静态链接了最小化 **LGPL-2.1** 构建的 FFmpeg（`--disable-gpl --disable-nonfree`）。
- 其他第三方开源组件许可（GPUI、gpui-component、Lucide Icons、RustCrypto 等）可在应用内「**关于 → 第三方开源许可**」中查看。
