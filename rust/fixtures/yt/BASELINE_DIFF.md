# T03 基线差异单（部分实测，2026-12-20）

> 状态：**未完成**。台式机当前代理出口触发 YouTube 人机验证（`Sign in to confirm you're not a bot`），
> 四项场景里三项采不到真实样本。本文只登记真测到的东西，测不到的明确写测不到，不拿合成数据凑。
> T05 的硬门控因此尚未满足：冻结 YT 夹具前需要干净节点重采多语言 DRC / 竖屏或 HDR / 直播三项。

## 环境

- 台式机 v3.2.4 发布包 yt-dlp 2026.11.23、mpv v0.41.0-244；现版代码与小主机基线 f08e91d 一致（仅发版版本号与 CRLF）。
- 代理：用户自己打开的 Windows 系统代理（注册表 ProxyEnable=1，本地 HTTP 端口）。现版 `_resolve_proxy_url`
  先查环境变量再查 HKCU 注册表，SSH 会话里直接读到，未改任何代理或网络配置。
- yt-dlp verbose 实锤：`JS runtimes: none`，bun/deno/node/quickjs 全部 unavailable，
  警告原文为无 JS 运行时提取已弃用、部分格式可能缺失；本次实际走 visionos client 拿到 48 个格式。
  这与 js-runtime 克隆给 yt-dlp 配 QuickJS 的动机对上了。Rust 侧口径：把「无 JS 运行时」当一等状态检测并提示，
  不要假设 formats 完整。

## 真测到的

### 点播直链（替代不了多语言 DRC 场景，但直链链路本身通了）

样本 `raw/dQw4w9WgXcQ.json`（4K Remaster，48 格式，含 AV1/VP9/H.264 到 2160p、Opus/AAC、5 语种字幕）。
它是今晚唯一没撞人机验证的视频；其余 30+ 候选（MrBeast 多语言、HDR 60fps、竖屏 shorts、直播新闻与 lofi、
超热门 MV）全部 bot check，android/ios/tv/mweb/web/android_vr 六个 client 同样被拦。

现版 `resolve_yt_play` 实跑：

- 只调 1 次 yt-dlp（包装计数验证），选出 `H.264 1080p 3038kbps (itag=137) | Opus 129kbps [en] | 字幕×2`。
- 选 H.264 不选 AV1 是设计行为不是 bug：同短边按等效码率画质优先，137 的 3038kbps 高于 399 AV1 的
  1142×1.35≈1542 和 248 VP9 的 1158×1.15≈1332；编码权重只作决胜手。T05 夹具应把这条钉死，
  防止 Rust 侧有人「优化」成编码优先。
- 限流探测：中段有界 Range 返回 206，不是 403，本节点今晚没触发 CDN 限流锁片，android 回退路径没机会实测。
  但 CDN 吞吐只有约 400KB/s（206，1MiB 用 2.3–2.6s），3Mbps 的 1080p 流勉强持平，mpv `--length=4`
  因持续缓冲 45 秒没播完。Rust 侧口径：限流判定只认 403 是对的，慢和限流是两件事，别合并。

mpv 无头（`--vo=null --ao=null --frames=25`，现版直链参数 + portable_config）9.2 秒干净退出，rc=0：

- `Selected decoder: h264`、`Using hardware decoding (d3d11va-copy)`、`VO: [null] 1920x1080 nv12`
- `Selected decoder: opus`、`AO: [null] 48000Hz stereo 2ch floatp`
- 两条字幕一条 `Failed to open`、一条加载成功。失败的那条疑似翻译字幕（tlang）端点问题，今晚没深挖；
  现版对字幕失败是静默容忍的，播放不受影响，Rust 侧保持这个容忍度即可，字幕别进硬验收。

### 人机验证回退（③④ 的一半）

直播链接 rFZHOHl-L8A 经现版 `resolve_yt_play`：正确识别 bot check，打印「当前代理节点触发 YouTube
人机验证（建议更换干净代理节点），回退 ytdl_hook」，返回 `direct=False, skip_throttle_probe=True,
force_android=False`，并透传代理与动态 ytdl_format。回退决策本身是对的；但要注意 ytdl_hook 在同一个
被标记的出口上大概率同样撞验证，也就是说这个回退今晚救不了播放，它救的是「不崩、给明确提示」。
Rust 侧口径：保留回退，但提示文案值得在 Rust 版里把「换节点」说得更靠前。

### SSH 会话的设备画像坑（新发现，T10/T14 相关）

SSH（session 0）里 `_detect_display_info` 读到 1024x768@60Hz，于是画像上限 1080p——台式机真屏不是这个数，
4K/2K 档位今晚根本没被测到。日用从桌面会话启动没这个问题，但它说明：无显示会话下画像会静默降档而不是报错。
Rust 侧口径：`HardwareProbe` 应区分「探到真屏」和「回退默认值」，CLI 无头场景允许用户覆盖上限；
T14 真机验收必须在桌面会话跑，SSH 结果不能当画像证据。

## 没测到的（待干净节点补采）

1. ① 多语言含 DRC：MrBeast 等多音轨视频全部 bot check。非 DRC 优先、原声优先的排序今晚零真实证据，
   只有代码和旧单测。样本 Rick 只有 en 单语、无 DRC 格式。
2. ② 竖屏短边与 HDR/60fps 权重：候选全部 bot check。Rick 是横屏 SDR 25fps，HDR 位和高帧率位没被激活过。
3. ③ 限流 403 → android：今晚是 206，没触发。这项本质上靠运气，补采时若仍不限流，接受「确认实测状态为
   不限流 + 合成 403 夹具」并在此注明。
4. ④ 直播回退 ytdl_hook 的完整版：只测到 bot check 回退，没测到 `is_live` 分支（`pick_yt_streams` 的
   「直播流走 ytdl_hook」）和 mpv 真拉直播流。
5. 真窗口 HDR 输出、实际出声、硬解下掉帧情况：无头测不了，等用户不用电脑时在桌面会话一次补完。

## 结论

今晚没发现现版选流逻辑的真 bug；发现的是环境事实三条（出口被标记、无 JS 运行时、SSH 画像降档）
加一个字幕容忍点。**不要据此冻结全部 YT 夹具**：点播横屏 SDR 这条可以冻，DRC/竖屏/HDR/直播等补采。
