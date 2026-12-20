# T03 基线差异单（2026-12-20，含同日晚云端补采）

> 状态：**选流逻辑三项已用真实样本补齐，T05 可以冻夹具**。第一轮台式机代理出口触发人机验证，
> 只测到点播横屏；同日晚用户拍板用 Muse 云端出口慢速补采，多语言、HDR/60fps、竖屏、真实直播
> 四份真实格式表全部到手，并喂台式机现版 `pick_yt_streams` 真跑。没验到的只剩播放层：
> 云端样本的 CDN 地址绑出口 IP，mpv 真拉流、真窗口 HDR、实际出声仍待 T14 在桌面会话补。
> 下面的第一轮记录原样保留，补采结论在文末「云端补采」一节。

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

---

## 云端补采（2026-12-20 晚，用户拍板）

### 条件对齐与节奏

- 云端 venv 钉 yt-dlp 2026.11.23，与台式机发布包同版；参数照现版 `_run_ytdlp_json`
  （`--no-warnings -J --no-playlist --socket-timeout 8`），云端有 Node 所以额外加
  `--no-js-runtimes` 复现台式机状态。四次请求 verbose 均为 `JS runtimes: none`、
  `Downloading visionos player API JSON`，client 与台式机一致，格式 `format_note` 都带 VISI。
- 节奏：单发探路通了才继续，每次间隔 45–50 秒，全程只发 6 个请求（4 份到手，
  另两个候选一个是私有视频、一个直播已结束），没撞人机验证，没换 client，没用 cookies。
- 选流在台式机上跑：只读导入 `WorkBuddy\重置版\legacy` 现版（PYTHONDONTWRITEBYTECODE，
  不写 pycache），样本 URL 已换占位地址——`pick_yt_streams` 只看 url 是否存在和 protocol 字段，
  逻辑不受影响。SSH 画像实测 1024x768@60、上限 1080p、GPU 认出 RTX 5060（全编码硬解）；
  2K/4K/老卡档位用 `pick_yt_streams(info, profile=...)` 的显式参数注入，下面逐条标注注入，
  不拿 SSH 结果冒充真屏证据。

### ① 多语言原声（`raw/0e3GPea1Tyg.json`，MrBeast，203 格式）

120 条音轨、24 种语言，`en-US original (default)` 的 `language_preference=10`，配音轨全是 -1。
所有画像下都选 `251-23 English (US) original (default) Opus 125kbps`——注意原声音轨码率
（125.3）其实低于印尼语配音（134.4），原声优先是真压过码率的，不是碰巧。视频选 H.264 1080p
3046kbps（这条视频最高就 1080p SDR 24fps，2K/4K 注入画像结果不变），字幕 2 条。
这条视频没有 DRC 格式，DRC 证据在下面两份里。

### ② HDR/60fps 与 DRC（`raw/LXb3EKWsInQ.json`，Costa Rica 4K60 HDR，68 格式）

HDR10 梯子完整（VP9.2 `vp9.2` + AV1 10bit，144p 到 2160p60），SDR 梯子并排存在，
音轨带 `139/249/250/140/251-drc`。现版选择：

- SSH 实际（1080p 上限）：VP9 1080p60 HDR 6691kbps（itag=335）。等效码率 6691×1.15=7695
  赢 AV1 HDR 5102×1.35=6887，HDR 位和高帧率位都真激活了，同短边 SDR H.264（299）没截胡。
- 注入 2K：AV1 1440p60 HDR 13983（700），等效 18877 对 VP9.2 的 18652，窄胜。
- 注入 4K：AV1 2160p60 HDR 24632（701），等效 33253.3 对 VP9.2 337 的 33228.4，
  只赢 25kbps。**T05 夹具必须钉死这条**：浮点或取整口径差一点，Rust 侧就会翻选 337，
  这正是等效码率系数和 `round(eff_br,1)` 要逐字对齐的地方。
- 注入 4K 30Hz：仍选 701。这条视频 HDR 梯子只有 60fps，高帧率位关不关都不改结果，
  所以 30Hz 屏的行为这份样本证明不了，合成夹具补。
- 注入老卡（无 VP9 硬解）：正确退到 H.264 1080p60 SDR 4231（299），HDR 没截胡，保护逻辑真生效。
- DRC：选非 DRC 的 251（132.567kbps），而 251-drc 是 132.7、码率还略高。
  没有 DRC 过滤的话排序会把 DRC 顶上来，这份样本证明过滤不是摆设。

### ② 竖屏短边（`raw/CF2CI4xbUxw.json`，1080x1920 Short，44 格式）

- SSH 实际：H.264 1080x1920 468kbps（137）。上限 1080 按短边比，1080x1920 没被误杀，
  `vdesc` 也正确写成 `1080x1920` 而不是 `1920p`。
- 注入 720 上限：720x1280（136），短边分级在竖屏上成立。
- 真实梯子有个意外档：608x1080 标着 `480p`（779/780/787/788，VP9/AV1 双码率）。
  短边 608 现版照数值处理没问题，但 T05 合成边界别假设梯子只有标准档位。
- 音轨同样带 DRC，选非 DRC 251。

### ④ 直播 is_live（`raw/53SxFKpbKDE.json`，Sky News 真直播，8 格式）

`is_live=True, live_status=is_live`，全 `m3u8_native`：H.264 视频梯子到 1080p60（312），
音轨 233/234 的 `acodec=None`（Default low/high）。所有画像下 `pick_yt_streams` 都返回
`fallback_ytdl=True, reason=直播流走 ytdl_hook`。回退的下一环也离线验了：拿现版
`build_ytdl_format` 生成的表达式对这份真实格式表跑 yt-dlp `--load-info-json --simulate`，
选中 `312+234`（1080p + high 音轨），表达式前两段要的 av01/vp9 直播里没有，
靠第三段兜住，`acodec=None` 的音轨 `bestaudio` 能认。mpv 真拉直播流没测，留 T14。

### 新发现：直链优先会让出不少码率（不是 bug，但值得用户拍板）

visionos 给的是双梯子：https DASH 和 `m3u8_native` HLS 同分辨率并存，HLS 码率明显更高。
现版排序把直链协议排在等效码率前面，所以永远选 https：

- 竖屏 1080x1920 H.264：选 https 468kbps，HLS 同档 1470kbps，差 3 倍。
- HDR 1080p60 VP9.2：选 https 6691，HLS 8048；MrBeast 1080p H.264：3046 对 4700，
  Rick 同样 3038 对 4688。

选 https 有理由（Range 限流探测、mpv 直链拖动、单文件），第一轮 mpv 真播的也是这条路，
所以我不当 bug 登记、T05 先原样冻结。但画质差是真的，尤其竖屏和低码率视频；
Rust 版要不要给 HLS 一个机会（比如直链码率低于 HLS 一定比例时改选），
需要先实测 mpv 播 visionos HLS 的拖动和限流表现，这归 T14 之后的用户决策，别在 T05 偷偷改。

### 还剩什么待补

1. mpv 真拉这四类流（云端 CDN 地址绑出口 IP，台式机拉不了）、真窗口 HDR 输出、实际出声、
   硬解掉帧：等台式机有干净出口或 T14 桌面会话一次补。
2. ③ 403 限流回退仍没触发过：接受「实测不限流（206）+ 合成 403 夹具」，云端出口的限流
   状态不代表日用节点，今晚没去探云端 CDN，省得把出口打热。
3. 30Hz 屏高帧率位、老卡 360p 下限等真实样本盖不住的边界，合成夹具补，样本结构以这四份为准。

### 门控判断

T03 的硬门控目的是「别把没验过的选流行为焊进夹具」。多语言原声、DRC 过滤、HDR/60fps 权重、
竖屏短边、直播 is_live 回退加 ytdl_format 兜底，现在都有真实格式表加现版真跑的证据，
我认为门控算过，T05 可以开；播放层待补项不阻塞冻夹具，但 T14 验收前必须清掉，
不能因为夹具冻了就当能日用。
