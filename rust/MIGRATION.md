# 从 Python 版迁移到 Rust 版（BiliYTPlayer v4.0.0）

> 适用对象：正在使用现版 Python `BiliYTPlayer`（`legacy/version.py` 记为 `3.2.3`，桌面发布包沿用 `v3.2.4` 布局）的用户。

## 一句话总结

- **油猴脚本零改动，不用重装。**
- **登录凭据（`.env`）新旧共用，免重登。**
- **不需要再跑独立的 `biliyt-forwarder.exe` 转发器**：Rust 版 `BiliYTPlayer` 原生支持 `biliyt://` 协议与单实例热唤起。
- **Rust 版 4.0 接替 Python v3.2.4**：当前版本号 `4.0.0`，这是一次大修，不是在 3.2.x 上打补丁。部分交互/真机项仍在收口中，切换前请先看文末「已知差异与未验证项」。

---

## 1. 油猴脚本：不用重装

浏览器端的 [`extras/biliyt-link/biliyt_launcher.user.js`](../extras/biliyt-link/biliyt_launcher.user.js) **一行未改**，继续拼装 `biliyt://open?url=` + `encodeURIComponent(当前页面链接)`。

- Rust 版解析器直接兼容 `biliyt://open?url=...` 以及 Windows Shell 规范化后的 `biliyt://open/?url=...`，同时拦截 `file://` 等非法跳转。
- 已安装 Tampermonkey 脚本的用户**无需重新安装或修改配置**。

---

## 2. 登录态 `.env`：新旧共用，免重登

Rust 版与 Python 版读取同一路径、同一格式的 `.env`（含 `SESSDATA`）：

- **Windows**：`%APPDATA%\BiliYTPlayer\.env`
- **Linux**：`${XDG_CONFIG_HOME:-~/.config}/BiliYTPlayer/.env`（Rust 版写入时强制 `0600` 权限并原子替换）

升级、并存、卸载（`install.sh --uninstall`）都不会删除或破坏该文件。

---

## 3. 卸载老转发器（Windows，可选但推荐）

如果你此前装过 `extras/biliyt-link/` 的 `biliyt-forwarder.exe`：

**方式 A（推荐）：** 运行旧转发器目录里的 `卸载.bat`（内部执行 `biliyt-forwarder.exe --uninstall`）。

**方式 B（手动）：**
1. 删除注册表项 `HKCU\Software\Classes\biliyt`（如果曾以管理员身份用 `--hkcr` 注册过全局协议，也删除 `HKCR\biliyt`）。
   ```powershell
   reg delete "HKCU\Software\Classes\biliyt" /f
   ```
2. 删除旧转发器文件 `biliyt-forwarder.exe` 与生成的 `forwarder_config.json`（若使用 `extras/biliyt-link/register_biliyt_protocol.py`，也可执行 `python register_biliyt_protocol.py --unregister`）。

---

## 4. 安装与 `biliyt://` 协议注册

### 自动注册 vs 手动注册（以源码为准）

- **打包版首次启动会自动注册**：`BiliYTPlayer` 在启动初始化时调用 `ensure_protocol_registered(current_exe, false)`。若当前协议已指向同一路径且完整则跳过写入；若从旧版/旧路径搬迁则自动覆写自愈。
- **开发态构建路径会自动跳过**：如果可执行文件路径位于 Cargo 的 `target/debug/`、`target/release/` 或 `target/.../deps/` 下，启动时不会抢占正式安装的协议关联。
- **手动强制注册 / 注销**（Windows 与 Linux 通用）：
  ```text
  BiliYTPlayer(.exe) --register-protocol
  BiliYTPlayer(.exe) --unregister-protocol
  ```

### Windows

1. 解压 `BiliYTPlayer-v4.0.0-win64.zip` 到固定目录（移动目录后重新启动一次即可自动更新协议路径）。
2. 确保先退出旧版 Python `BiliYTPlayer.exe`（两者刻意共用单实例互斥体 `Local\BiliYTPlayer_SingleInstance`，避免双开抢占 `mpv` 管道）。
3. 双击 `BiliYTPlayer.exe` 启动，程序会自动把 `HKCU\Software\Classes\biliyt` 更新指向当前 exe；也可显式执行 `.\BiliYTPlayer.exe --register-protocol`。

### Linux

1. 解压 `BiliYTPlayer-v4.0.0-linux-x86_64.tar.gz` 并运行 `./install.sh`：
   - 安装到 `${XDG_DATA_HOME:-~/.local/share}/BiliYTPlayer/`（保持 exe、`biliyt-cli`、`bili-ipc.lua`、`config/` 同级）；
   - 在 `~/.local/bin/` 创建符号链接；
   - 写入 `${XDG_DATA_HOME:-~/.local/share}/applications/biliytplayer.desktop` 并尝试调用 `BiliYTPlayer --register-protocol`（缺少 `xdg-mime` 时只提示不中断安装）。
2. 若系统未装 `mpv` / `yt-dlp`，按 `install.sh` 或 `biliyt-cli check-deps` 给出的 `apt` 提示自行安装。

---

## 5. 回滚到 Python 版

随时可以无损回滚，`.env` 登录态无需重登：

### Windows
1. 关闭 Rust 版 `BiliYTPlayer.exe`。
2. （可选）注销 Rust 版协议：
   ```powershell
   .\BiliYTPlayer.exe --unregister-protocol
   ```
3. 把 `biliyt://` 协议指回旧版：
   - 若旧版使用转发器：运行 `extras/biliyt-link/安装.bat`（或把旧版 `BiliYTPlayer.exe` 拖到 `安装.bat` 上）；
   - 若想让协议直接指向旧版 `BiliYTPlayer.exe`：运行
     ```powershell
     python extras\biliyt-link\register_biliyt_protocol.py "C:\路径\到旧版\BiliYTPlayer.exe"
     ```
4. 启动旧版 Python `BiliYTPlayer.exe`。

### Linux
1. 运行 `~/.local/share/BiliYTPlayer/install.sh --uninstall`（移除安装目录、符号链接与 `.desktop` 并注销协议，保留 `~/.config/BiliYTPlayer/.env`）。
2. 按原方式运行你的 Python 版脚本。

---

## 6. 已知差异与未验证项

### 已知差异
- **版本号**：Rust 重构版定为 `4.0.0`（即 4.0），正式接替 Python 版 v3.2.4 的编号；`legacy/version.py` 仍记 `3.2.3`，没有回改。窗口标题、CLI `--version` 与发布包名都显示三段式 `4.0.0`，沿用 Python 版惯例。
- **MD 媒体页修复仅在 Rust 版**：B 站 `pgc/review/user?media_id=` 当前已不再返回 `episodes`，Rust 版（T14）会在无 `episodes` 时按 `result.media.season_id` 兜底查询 season 接口播放第一集；`legacy/` Python 版未同步修改。另外，MD 兜底播放目前仍不拉取该 season 的全集切集列表（仅播第一集）。
- **配置结构变化**：Rust 版改为分层配置目录 `config/`（`mpv-common.conf` + `mpv-windows.conf` / `mpv-linux.conf`），运行时合并输出到缓存目录后以 `--config-dir` 传给 `mpv`，不再依赖 `mpv-portable/portable_config/mpv.conf`。
- **附带无头 CLI**：发布包新增 `biliyt-cli`（`play` / `login` / `probe-device` / `check-deps`）。
- **Release 静默与开发日志**：Release 默认完全不写日志；如需排障可设置 `BILIYTPLAYER_LOG=1`（Unix 下日志权限收紧为 `0600`）。注意 `mpv.log` 可能记录命令行中的 `SESSDATA`，请勿外传。
- **单实例热唤起**：Rust 版通过本机 IPC 通道传递唤起 URL，不再借道剪贴板。

### 待补充验收状态（待人工/真机核对）

> 以下条目基于 T14 静默验收口径，留给合入与发版验收时更新：

- [ ] Windows 真窗口显示、状态栏 4K 画像、历史记录区渲染、系统托盘（最小化 / 恢复 / 右键 / 退出）
- [ ] Windows 实际音频输出（WASAPI 独占 `50ms` 稳定性与媒体键暂停浏览器）
- [ ] 真窗口 HDR10 / 杜比视界画面与真杜比音轨实测
- [ ] 冷启动扫码二维码绘制与真人扫码闭环
- [ ] 浏览器内点击油猴 ▶ 按钮（冷启动与热唤起各一次）
- [ ] 退出重开后的剪贴板监听恢复（GUI 交互态）
- [ ] YouTube 4K 直链真机播放与 403 限流回退（需干净节点）
- [ ] Windows 发布包 `BiliYTPlayer-v4.0.0-win64.zip` 实机打包与解压后 `Ctrl+←/→` 切集复验
- [ ] <!-- 预留：Muse 验收状态补写位置 -->
