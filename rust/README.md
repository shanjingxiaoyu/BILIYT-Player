# BiliYTPlayer (Rust 重构版)

> 版本：`4.0.0`（4.0，接替 Python 版 v3.2.4；以 [`Cargo.toml`](Cargo.toml) `[workspace.package]` 为唯一来源）

这是 BiliYTPlayer 的 Rust 重构工作区，负责「解析 B 站 / YouTube 链接与选流 → 拉起并控制本地 `mpv` 播放」，解码、渲染、HDR 色调映射与音频输出仍全部交给 `mpv`。

从现版 Python 迁移的用户请先看 [MIGRATION.md](MIGRATION.md)。开发红线与历史根因统一见仓库文档 [docs/维护手册.md](../docs/维护手册.md)。

---

## 六 crate 架构

依赖严格无环，方向如下：

```text
biliyt-core  ←  biliyt-net / biliyt-platform  ←  biliyt-runtime  ←  biliyt-cli / biliyt-app
```

| Crate | 职责 |
|---|---|
| `biliyt-core` | 纯逻辑层：链接识别（BV/EP/SS/MD/YouTube）、WBI 签名、API 响应解析（含 MD 无 `episodes` 时提取 `season_id`）、选流、YouTube 限流策略、mpv 三模式参数拼装与脱敏、切集标题清洗 |
| `biliyt-net` | 网络与子进程层：基于 `reqwest` 的 B 站 API / 扫码客户端、YouTube Range 中段探测、`yt-dlp` 与 `mpv` 子进程封装 |
| `biliyt-platform` | 跨平台抽象与原生后端：冻结 10 个平台 trait、通用 `.env`（`0600` 原子写）/ IPC 编解码 / 三步清退与切集代次协调器；`linux/` 与 `win/` 各自实现原生剪贴板、单实例、系统代理、硬件探测、进程守卫、mpv IPC、媒体键暂停、协议注册、依赖检查 |
| `biliyt-runtime` | 共享播放运行时：单份 B 站 / YouTube 播放编排、配置红线校验与运行时 `mpv.conf` 合并、代理与设备画像解析、依赖检查（供 CLI 与 App 共用，绝不引入 GUI 框架） |
| `biliyt-cli` | 无头命令行工具（二进制名 `biliyt-cli`）：提供 `play`、`login`、`probe-device`、`check-deps` 子命令 |
| `biliyt-app` | `egui`/`eframe`（Glow）桌面 GUI 与系统托盘（打包二进制改名为 `BiliYTPlayer` / `BiliYTPlayer.exe`），支持 `--register-protocol`、`--unregister-protocol` 与 `biliyt://` 启动参数 |

---

## 构建

工作区使用 Rust `stable`（edition `2021`，无 `rust-toolchain` 文件），构建命令统一在 `rust/` 目录下加 `--locked`。

### Linux 系统依赖（Debian / Ubuntu）

```bash
# 编译期 GUI/窗口开发库
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev \
  libxrandr-dev libxi-dev libgl1-mesa-dev libegl-dev

# 运行期依赖（测试中的真机用例也会用到 mpv / ffmpeg / xvfb）
sudo apt-get install -y --no-install-recommends mpv ffmpeg xvfb yt-dlp
```

构建 Release：

```bash
cd rust
cargo build --release --locked -p biliyt-app -p biliyt-cli -j 4
# 若本地已预缓存依赖，可追加 --offline
```

### Windows

- 安装 Rust `stable` MSVC 工具链（`x86_64-pc-windows-msvc`）与 Visual Studio Build Tools（C++ 桌面组件）。
- `biliyt-app` 在 Release 下启用 `windows_subsystem = "windows"`，双击无控制台黑框。
- 无需安装额外 GUI 系统库（Win32 后端零外部依赖手写）。

```powershell
cd rust
cargo build --release --locked -p biliyt-app -p biliyt-cli -j 4
```

### macOS（验证范围）

目前 CI 仅编译和测试 `biliyt-core` 与 `biliyt-cli`（用于检验非 Linux/Windows 平台下通用层兼容性）：

```bash
cd rust
cargo build --locked -p biliyt-core -p biliyt-cli
```

---

## 打包与安装

### Windows 便携包

`rust/scripts/package-windows.ps1`（纯 ASCII，兼容 PowerShell 5.1）产出 `dist/BiliYTPlayer-v<版本>-win64.zip`：

```powershell
# 默认查找仓库根 mpv-portable\，输出到 dist\
powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1

# 指定已有 mpv-portable 目录、并发数与输出目录；也可 -SkipBuild / -Offline
powershell -ExecutionPolicy Bypass -File rust\scripts\package-windows.ps1 `
  -MpvPortableDir D:\tools\mpv-portable -OutDir dist -Jobs 4
```

包内布局（沿用现版骨架并补齐 Rust 所需目录）：
- `BiliYTPlayer.exe`（由 `biliyt-app.exe` 改名）
- `biliyt-cli.exe`
- `bili-ipc.lua`（红线 5/19：必须与 exe 同级）
- `config/`（完整 `rust/config/`：`mpv-common.conf`、`mpv-windows.conf`、`mpv-linux.conf`、`input.conf`、`scripts/`）
- `mpv-portable/`（保留 `mpv.exe`、`yt-dlp.exe`、`d3dcompiler_43.dll`、`fonts.conf` 等与空 `portable_config/scripts/`；排除旧 `portable_config/mpv.conf`、`cache/`、`watch_later/`、`logs/`、`*.log` 与 `.env`）
- `biliyt_launcher.user.js`、`README.md`、`MIGRATION.md`

脚本内置暂存目录与 zip 条目双重硬自检：缺失必需文件、出现 `.env` / `*.log` / `cache` / `watch_later` / `logs` / 旧 `portable_config/mpv.conf` 或 `bili-ipc.lua` 副本不一致都会直接非零退出，并打印文件大小与 SHA256。

### Linux 压缩包与安装脚本

Linux 使用系统 `mpv` / `yt-dlp`，不做 AppImage。打包脚本产出 `dist/BiliYTPlayer-v<版本>-linux-x86_64.tar.gz`：

```bash
# 正常构建并打包
./rust/scripts/package-linux.sh

# 复用已有 release 产物 / 调整并发 / 离线构建
SKIP_BUILD=1 JOBS=4 ./rust/scripts/package-linux.sh
CARGO_OFFLINE=1 JOBS=4 ./rust/scripts/package-linux.sh
```

解压后用户级安装 / 卸载（幂等，不自动 `sudo apt`）：

```bash
tar -xzf BiliYTPlayer-v4.0.0-linux-x86_64.tar.gz
cd BiliYTPlayer-v4.0.0-linux-x86_64
./install.sh

# 卸载（删除安装目录、符号链接与 .desktop 并注销 biliyt://，绝不动 .env）
~/.local/share/BiliYTPlayer/install.sh --uninstall
```

安装布局：
- 程序与配置：`${XDG_DATA_HOME:-~/.local/share}/BiliYTPlayer/`（保持 `BiliYTPlayer`、`biliyt-cli`、`bili-ipc.lua`、`config/` 同级）
- 命令行入口：`~/.local/bin/BiliYTPlayer` 与 `~/.local/bin/biliyt-cli`（符号链接；Linux 下 `/proc/self/exe` 自动解析到真路径，同级配置发现不受影响）
- 桌面入口：`${XDG_DATA_HOME:-~/.local/share}/applications/biliytplayer.desktop`（`Exec` 指向真路径），并尝试调用 `BiliYTPlayer --register-protocol`

---

## 配置与依赖发现顺序

### 1. mpv 配置目录（`biliyt-runtime`）

源配置目录解析顺序（`resolve_config_dir`）：
1. 显式参数（CLI `--config-dir`）
2. 环境变量 `BILIYT_CONFIG_DIR`
3. 可执行文件附近（依次检查 `config`、`../config`、`../../config`、`../../../config`，要求目录内存在 `mpv-common.conf`）
4. 当前工作目录 `./rust/config`、`./config`
5. 兜底 `./rust/config`

运行时合并规则（`prepare_runtime_config_dir`）：
- 若源目录已有 `mpv.conf`，直接使用源目录，绝不覆盖用户配置。
- 否则校验红线 10（全局选项必须在第一个 `[profile]` 段头之前），将 `mpv-common.conf` + `mpv-<platform>.conf` 合并写入独立运行时目录（不回写安装目录），并复制 `input.conf` 与 `scripts/`（排除 `bili-ipc.lua` 避免重复加载）：
  - 若设置 `BILIYT_RUNTIME_CONFIG_DIR` 则使用该目录；
  - Windows 默认 `%LOCALAPPDATA%\BiliYTPlayer\runtime\mpv-config-<hash>\`；
  - Linux 默认 `${XDG_CACHE_HOME:-~/.cache}/biliyt-cli/mpv-config-<hash>/`。
- 启动 mpv 时显式传 `--config-dir=<运行时目录>`，覆盖 mpv 自带 `portable_config/` 自动发现。

> 注：GUI 后台依赖检查的 Windows 实现（`win/deps.rs` `discover_win_mpv_conf`）仍会先看 `exe_dir\mpv-portable\portable_config`，再看 `exe_dir\config`。因此 Windows 打包脚本刻意不复制旧 `portable_config/mpv.conf`，只留空 `portable_config/scripts/`。

### 2. `bili-ipc.lua` 脚本（红线 5 / 19）

1. 若沿用用户已有 `mpv.conf` 目录且该目录 `scripts/bili-ipc.lua` 存在，mpv 会自动加载，不重复传 `--script=`；
2. 否则按顺序发现：显式 `--lua-script` → `BILIYT_LUA_SCRIPT` → exe 同级 `bili-ipc.lua` → `<源配置目录>/scripts/bili-ipc.lua`。

### 3. `mpv` 与 `yt-dlp`

- **`mpv`**：显式 `--mpv` → `BILIYT_MPV_PATH` → exe 同级 `mpv-portable/mpv(.exe)` → `PATH`
- **`yt-dlp`**：显式 `--ytdlp` → `BILIYT_YTDLP_PATH` → exe 同级 `mpv-portable/yt-dlp(.exe)` → exe 同级 `yt-dlp(.exe)` → Unix `~/.local/bin/yt-dlp` → `PATH`
- **`mpv-mpris`（Linux 可选）**：想让键盘媒体键、GNOME/KDE 媒体控件和 `playerctl` 控本程序拉起的 mpv，就 `sudo apt install mpv-mpris`。程序每次起播会按常见发行版路径探测 `mpris.so` 并显式 `--script=` 加载——这一步省不掉，因为本程序带 `--config-dir`，mpv 不会去看 `/etc/mpv/scripts/` 里的软链。没装就安静跳过，播放不受影响；`BILIYT_MPRIS_PATH` 可指到别处（指到不存在的路径等于关掉）。

### 4. 登录态 `.env`

1. 显式 `--env`
2. 环境变量 `BILIYT_ENV_PATH`
3. 平台默认路径：
   - Windows：`%APPDATA%\BiliYTPlayer\.env`
   - Linux：`${XDG_CONFIG_HOME:-~/.config}/BiliYTPlayer/.env`（写入强制 `0600` 权限与原子替换）
4. 兜底 `./.env`

---

## 环境变量清单

汇总自 `rust/crates/` 全量源码检索：

| 环境变量 | 作用 |
|---|---|
| `BILIYT_MPV_PATH` | 指定 `mpv` 可执行文件路径（设置后严格校验存在性） |
| `BILIYT_YTDLP_PATH` | 指定 `yt-dlp` 可执行文件路径（设置后严格校验存在性） |
| `BILIYT_CONFIG_DIR` | 指定 mpv 源配置目录路径 |
| `BILIYT_RUNTIME_CONFIG_DIR` | 指定运行时合并 `mpv.conf` 输出目录（不回写源配置目录） |
| `BILIYT_ENV_PATH` | 指定 `.env` 登录态文件路径 |
| `BILIYT_IPC_PATH` | 指定 mpv IPC socket / 命名管道地址 |
| `BILIYT_LUA_SCRIPT` | 指定 `bili-ipc.lua` 脚本路径 |
| `BILIYT_MPRIS_PATH` | Linux：指定 `mpv-mpris` 的 `mpris.so` 路径（设置后严格校验存在性，指到不存在的路径即关闭 MPRIS；不设则按常见发行版路径探测） |
| `BILIYT_API_BASE` | 覆盖 B 站 API 基础地址（**仅限 loopback**，测试 mock 用） |
| `BILIYT_PASSPORT_BASE` | 覆盖 B 站扫码 API 基础地址（**仅限 loopback**，测试 mock 用） |
| `BILIYT_PROXY` | 显式覆盖代理 URL（优先于 `HTTPS_PROXY` 与系统代理） |
| `BILIYT_NO_PROXY` | 设为 `1` / `true` / `TRUE` / `yes` 时禁用代理探测（直连） |
| `BILIYT_NO_TRAY` | 设为 `1` 时禁用系统托盘，关闭窗口直接退出 |
| `BILIYTPLAYER_LOG` | 设为 `1` 时在 Release 构建也开启开发日志（`app-dev.log` 与 `mpv.log`，Unix 下收紧为 `0600`；默认 Release 完全静默）。注意：`mpv.log` 可能包含命令行中的 `SESSDATA` 等凭据，切勿外传 |

---

## 测试

```bash
cd rust

# 全工作区测试（Linux 推荐 --test-threads=1，缺 mpv/ffmpeg/Xvfb 的真机用例会自动 SKIP）
cargo test --workspace --locked -- --test-threads=1

# 静态检查（零警告门禁）
cargo clippy --workspace --all-targets --locked -- -D warnings
```

离线 Python 基线 parity 校验（在仓库根执行）：

```bash
python3 rust/parity/verify_python_baseline.py
```

---

## 红线与维护入口

- 项目 19+ 条硬红线（根因与修法）、开工 SOP、验收清单：[`docs/维护手册.md`](../docs/维护手册.md)
- 现版 Python 用户迁移说明：[MIGRATION.md](MIGRATION.md)
- 工作区硬约束：[`AGENTS.md`](../AGENTS.md)
