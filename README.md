# BiliYTPlayer — 剪贴板直连播放器

> 复制 B 站 / YouTube 链接到剪贴板，自动用内置 mpv 播放。
> 支持 B 站 DASH 直链、杜比视界、HDR 动态映射、YouTube 最高 4K 流、
> **UP 主广告自动跳过**、**B 站弹幕**、**原生字幕（CC / AI）**。
>
> **v4.1.0：恢复广告跳过，支持自动测速和手动选服。** 打开「设置 → 跳过服务器」，
> 点击任意节点卡片后保存即可指定服务器。默认每周自动测速，升级无需删除旧配置。
> [下载 Windows x64 便携包](https://github.com/shierpuzi/BILIYT-Player/releases/latest/download/BiliYTPlayer.zip) · [更新记录](https://github.com/shierpuzi/BILIYT-Player/releases)

## 架构

```
bili_yt_player_qml.py    GUI 入口（PySide6 + QML），剪贴板监听 + 工作线程
ui/bridge.py             业务层 ↔ QML 信号桥（线程安全）
ui/Main.qml              主窗口：状态日志 / 播放历史 / 开关 / 按钮
ui/settings/             FluentUI 风格独立设置页面（7 页签）
ui/CloseDialog.qml       关闭询问（关闭程序 / 最小化到托盘）
ui/euikit/               EUIKit 5 个弹簧组件
app/app_config.py        general.conf（关闭行为 / 自启 / 画质）
app/quality.py           B 站画质档位与挑流规则
app/autostart.py         开机自启（HKCU Run）
app/tray.py              系统托盘

legacy/bili_yt_player.pyw  旧 tkinter 入口（保留，可回退）
legacy/bili_clipboard_dolby.py 后端核心：B 站 API 鉴权 / WBI 签名 / DASH 流提取 / mpv 启动参数
app/sponsor_servers.py   社区节点清单 / 测速选服 / 哈希片段查询与回退
legacy/sponsorblock.py   广告跳过：过滤 / 载荷构造 / 内嵌 Lua 跳过脚本
legacy/danmaku.py        弹幕：下载 / deflate 解压 / XML 解析 / ASS 转换 / 缓存
legacy/subtitle.py       原生字幕（CC / AI）：查询 / 下载 / ASS 转换
legacy/mpv_osc.py        受管 OSC：给 osc.lua 打补丁（彩色进度条 + 去广告时长）
legacy/osc_base.lua      基线 osc.lua（mpv v0.41.0-244-gaf9c81fa1，LGPLv2.1+）
mpv-portable/mpv.exe     播放器（所有解码、渲染、色调映射在此完成）
mpv-portable/yt-dlp.exe  YouTube URL 解析（由 mpv 内置 ytdl_hook 调用）
config/*.conf            各配置文件的参考副本
```

播放流程：剪贴板监听线程只做读取 + 正则匹配，检测到新链接入队；工作线程消费队列，调用 B 站 API 或 yt-dlp 解析出真实流地址，启动 mpv 播放。监听线程全程非阻塞。

广告跳过流程：工作线程拿到 `cid` 后查询 SponsorBlock 片段 → 过滤分类 → 载荷经环境变量传给 mpv 的 Lua 脚本 → mpv 在播放中比对进度并 seek 跳过。查询失败或超时一律静默降级，不影响播放。

弹幕/字幕流程：工作线程用同一个 `cid` 下载弹幕 XML 并转成 ASS，同时查询原生字幕，
两者作为两条字幕轨交给 mpv（弹幕主轨、字幕次轨）。任何一步失败都降级为「没有弹幕/字幕」，不影响播放。

## 使用

1. 从 **Releases** 下载二进制包（包含 `BiliYTPlayer.exe` + `mpv-portable/`）
2. 先从托盘退出旧版，完整解压后双击 `BiliYTPlayer.exe`，不要单独移动 EXE
3. B 站播放需先在「设置 → B站账号」配置有效登录状态。复制 B 站 / YouTube 视频链接到剪贴板即可播放
4. 主窗口有三个开关（广告跳过 / 弹幕 / 原生字幕）与「设置…」按钮
5. mpv 快捷键：`q` 退出、`f` 全屏、`` ` `` 查看渲染统计、`n` 跳到下一广告片段、`Enter` 撤销跳过

### 主窗口功能

| 控件 | 说明 |
|------|------|
| **状态日志** | 实时输出（初始化 / 播放 / 弹幕 / 跳过 / 错误） |
| **播放历史** | 记录时间、来源、标题、画质与跳过概要；**双击任意条目即可重播** |
| **暂停监听** | 临时停掉剪贴板监听，恢复后继续 |
| **清空历史** | 清空播放历史列表 |
| **设置…** | 打开独立设置页面（见下） |
| **自动跳过 UP 主广告** | SponsorBlock 广告跳过总开关 |
| **显示弹幕** / **显示原生字幕** | 两个功能总开关 |

所有设置**保存后播放下一个视频即生效**，无需重启。

### 设置页面

独立的 Fluent 风格设置窗口（左侧页签 + 右侧卡片），7 个页签：

| 页签 | 内容 |
|------|------|
| **通用** | 「点击 × 之后」→ 关闭程序 / 最小化到托盘；是否弹询问框；**开机自启** |
| **画质** | **画质上限**（自动 / 8K / 杜比视界 / HDR / 4K / 1080P60 / … / 360P） |
| **弹幕** | 不透明度、字号、存活时长、显示区域、描边、字体、屏蔽词与屏蔽类型、清空缓存 |
| **字幕** | 对齐位置（九宫格）、距边距离、字号、颜色、边框样式、恢复默认 |
| **广告跳过** | 11 个分类逐档选择（自动 / 手动 / 仅进度条 / 禁用）+ 色彩预览、撤销窗口、最短片段 |
| **跳过服务器** | 测试节点、周期设置、自动最快、点击卡片指定节点或输入 HTTPS 地址 |
| **B站账号** | SESSDATA 填写与在线校验（脱敏显示当前状态） |

### 关闭行为

点窗口右上角 `×` 时，默认弹出询问：

```
关闭 BiliYTPlayer
你想关闭程序，还是让它在后台继续监听剪贴板？
  ○ 关闭程序            — 停止剪贴板监听并退出
  ● 最小化到托盘        — 继续在后台监听剪贴板，点托盘图标恢复
  ☑ 以后不再显示这个询问
```

勾选「以后不再显示」并确定后，后续点 `×` 直接执行这次的选择，不再询问
（可在「设置 → 通用」里改回询问）。托盘图标菜单：显示主窗口 / 设置 / 退出。

### 从源码运行

```bash
# 1. 准备 mpv-portable（从 Releases 下载，或自行安装 mpv + yt-dlp）
#    目录结构：mpv-portable/mpv.exe、mpv-portable/yt-dlp.exe、mpv-portable/portable_config/

# 2. 安装依赖
pip install -r legacy/requirements.txt
pip install PySide6==6.9.2

# 3. 配置 B 站 SESSDATA（可选，未配置则无法播放 B 站）
#    首次运行会引导到「设置 → B站账号」，保存到 %APPDATA%\BiliYTPlayer\.env

# 4. 运行（QML 新界面）
python bili_yt_player_qml.py

#    旧 tkinter 界面仍可用于回退
pythonw legacy/bili_yt_player.pyw
```

## 打包

```bash
# QML 版（新）
python -m PyInstaller --noconfirm build_qml.spec
# 输出 dist/BiliYTPlayer.exe，与 mpv-portable/ 同级放置

# tkinter 版（旧，回退用）
cd legacy
python -m PyInstaller --noconfirm bili_yt_player.spec
```

## 广告自动跳过（BilibiliSponsorBlock）

数据来自 [BilibiliSponsorBlock 社区](https://github.com/BilibiliSponsorBlock/plugin) 的众包标注。
播放器仅向节点查询 BV 号 SHA-256 的前四位，在本地精确匹配 BV 号与分 P 的 CID，不发送 B 站 Cookie。

### 设置 → 跳过服务器

- 默认自动选择片段查询最快的可用节点，每周后台重测。可改为每次启动、每天、每 3 天、每 30 天或仅手动。
- 「测试全部节点」会刷新 [社区 v4 清单](https://nkbe.top/bilisponsorblock/servers.v4.json)，依次检测每个节点的 `/api/ready` 和 `/api/skipSegments/0000`。网络故障时使用有效缓存或内置快照。协议筛选只影响显示。
- 点击节点卡片即可切换为手动模式并填入地址，也可自填兼容社区接口的 HTTPS 地址。点击「保存」生效；「重测」和「复制」不会改变选择。手选节点故障时，本次会尝试其他社区节点，下个视频仍优先使用手选地址。所有节点失败也不阻止播放。
- 旧版默认地址自动迁移，旧的自定义 HTTPS 地址保留为手动模式。选择和测速记录分别存放在 `%APPDATA%\BiliYTPlayer` 下的 `sponsor_servers.json` 和 `sponsor_servers_cache.json`。关闭广告跳过会停止自动测速。

**交互顺序：先跳过，再提示。** 进入广告片段立即跳过，随后在画面上显示提示与倒计时；
倒计时内按 **Enter** 可撤销这次跳过（回到原位置，且该片段本次不再自动跳过）。

**进度条彩色区间**：跳过的片段会按分类在 mpv 进度条上显示为彩色色块（与浏览器插件一致），
右下角时长显示为「去广告后的时长 (-省下时长)」。

### 分类跳过档位

`sponsor` / `selfpromo` / `exclusive_access` / `interaction` / `poi_highlight` /
`intro` / `outro` / `preview` / `filler` / `music_offtopic` / `padding`

每个分类可设为四档之一（默认值对齐原作者插件）：

| 档位 | 行为 | 默认应用于 |
|------|------|-----------|
| 自动跳过 | 进入片段即跳，可 Enter 撤销 | sponsor、selfpromo、filler、music_offtopic、padding |
| 手动跳过 | 进度条显色，按 `n` 跳 | interaction、poi_highlight、intro、outro |
| 仅在进度条显示 | 只显色，不跳过 | exclusive_access、preview |
| 禁用 | 不查询、不显示 | — |

### 修改配置

**「设置 → 广告跳过」** 页面可逐类选择档位，并调整提示开关、撤销窗口、
最短片段长度与配色预览。**保存后播放下一个视频即生效**，无需重启。

也可直接编辑 `%APPDATA%\BiliYTPlayer\sponsorblock.conf`（首次运行自动生成，
仓库内 [config/sponsorblock.conf.example](config/sponsorblock.conf.example) 为同内容参考副本）。

### 快捷键

- `n` — 跳到下一个片段（manual 档位下进入片段后按此跳过）
- `Enter` — 撤销刚刚的自动跳过（由脚本强制接管，无需自行绑定）
- 关闭功能：GUI 勾选框取消，或配置里 `enabled = false`（此时连 API 都不请求）

### 降级保证

网络异常、超时、无片段数据时完全不干预播放。若 OSC 补丁因 mpv 版本变化而失效，
会自动回退到 mpv 内置 OSC（彩色进度条消失，但跳过功能与播放均正常）。

## 播放历史

历史列表使用 `ttk.Treeview`，记录时间、来源、标题与画质/音轨，
并额外显示本次跳过的段数与时长的概要。**双击任意条目即可重播该视频**。

## 弹幕与字幕

### 弹幕

复制 B 站链接播放时，自动下载该视频弹幕并以**外挂 ASS** 显示（不转码、不烧录，直播流同样可用）。

- **无需登录**：弹幕端点是公开接口，游客也可获取
- **不依赖 yt-dlp**：项目本来就走 DASH 直链、手里已有 `cid`，直接用 stdlib 下载并转换
- **保留率高**：轨道分配采用 Danmaku2ASS 式策略（弹幕尾部离开屏幕后轨道即可复用）。
  朴素实现会丢掉约 91% 的弹幕
- **显示区域决定保留率**：可用轨道数 = `画面高度 × display_region ÷ 行高`。
  显示区域调得越小，同时能容纳的弹幕越少。实测（3189 条弹幕的样本）：

  | display_region | 1080p 可用轨道 | 保留率 |
  |---|---|---|
  | 0.30（默认） | 6 | 70.2% |
  | 0.55 | 11 | 91.1% |
  | 0.80 | 16 | 97.6% |

  默认取 0.30 是为了让弹幕集中在画面上部、不干扰下方字幕；
  若你更在意「一条都不漏」，可在「弹幕设置…」里调大该值。
  丢弃过多时日志会给出提示。
- **字号按分辨率自动缩放**：B 站的字号字段是为 1080p 设计的绝对像素，
  直接照搬会让 4K 视频的弹幕只有 1.2% 屏高（小到看不清）。
  现在按 `视频高度 × font_size_ratio` 换算，各分辨率观感一致
- **自上而下紧贴堆叠**：与 B 站官方播放器一致，新弹幕优先占用最上面的空轨道
- **彩色**：保留弹幕原始颜色；滚动/顶部/底部三种模式分别处理
- **避让**：默认占画面上方 30%，下方留给原生字幕与进度条

### 原生字幕（CC / AI 字幕）

部分视频带字幕（实测抽样的视频中约一半有 `ai-zh`）。有则自动加载到**次字幕轨**，
与弹幕同时显示；没有则静默跳过。

**默认底部居中。** 「字幕设置…」按钮可调：

- **对齐位置** — 九宫格（底部/中部/顶部 × 左/中/右），默认**底部 中**
- **距边距离比例** — 视频高度 × 该值，默认 `0.06`（约 6%）
- **字号比例**、**字体**
- **文字颜色 / 底框颜色**
- **不透明度**
- **边框样式** — 不透明底框（推荐，任何画面都清晰）或仅描边
- **恢复默认**

配置写在 `%APPDATA%\BiliYTPlayer\subtitle.conf`（首次运行自动生成，
仓库内 [config/subtitle.conf.example](config/subtitle.conf.example) 为参考副本）。

> **注意**：这里说的「字幕」是 B 站通过 API 提供的字幕。
> UP 主**压制在画面里的硬字幕**是视频像素的一部分，任何播放器都无法调整其位置或样式。

| | 弹幕 | 原生字幕 |
|---|---|---|
| 需要登录 | 否 | 是（复用 SESSDATA） |
| 覆盖率 | 几乎全部视频 | 部分视频 |
| 字幕轨 | 主轨（sid=1） | 次轨（secondary-sid=2） |
| 默认位置 | 画面上方（留白给字幕） | 底部居中 |
| 配置文件 | `danmaku.conf` | `subtitle.conf` |

### 配置与开关

主窗口有三个勾选框：**自动跳过 UP 主广告**、**显示弹幕**、**显示原生字幕**。
**「弹幕设置…」** 可调弹幕的不透明度、字号、滚动/固定存活时长、显示区域、
描边、字体、屏蔽关键词与屏蔽类型，并可一键清空缓存。
**「字幕设置…」** 见上一节。

也可直接编辑对应 conf 文件（首次运行自动生成，
[config/danmaku.conf.example](config/danmaku.conf.example) 与
[config/subtitle.conf.example](config/subtitle.conf.example) 为参考副本）。
**改完播放下一个视频即生效。**

弹幕与字幕的 ASS 缓存在 `%APPDATA%\BiliYTPlayer\cache\`，文件名含分辨率与**样式指纹**
（改了位置/字号会自动生成新文件，不会命中旧缓存），超出上限按最久未用自动清理。

## 关键设计

- **B 站直连**：裸 socket HTTPS 直连 B 站 API，避免 `requests` 库在 Windows 下的代理探测延迟
- **YouTube 代理**：mpv 不会自动读取环境变量代理，`launch_player` 会显式传 `--http-proxy`（mpv 拉 CDN 流）和 `--ytdl-raw-options=...,proxy=`（yt-dlp 解析 URL）。代理检测支持环境变量 / Windows 系统代理 / socks5→http 端口探测 / PAC 识别
- **HDR 动态映射**：`mpv.conf` 通过 `profile-cond` 依据视频源色彩空间自动切换 HDR10 / HLG / SDR 映射参数
- **DASH 同步**：`video-sync=audio` 让视频服从音频时钟，避免 B 站 / YouTube 双 CDN 分离流时钟打架导致卡顿
- **广告跳过分层**：Python 只负责「查什么」（HTTP 查询 + 过滤 + 传参），seek 全部交给 mpv 的 Lua 脚本。mpv 的 Lua 环境没有 HTTP 客户端，因此这个分工是唯一可行解
- **载荷走环境变量**：`--script-opts` 以逗号分隔键值，而 JSON 必然含逗号会被截断，故经 `BSPONSOR_PAYLOAD` 传递
- **受管 OSC 的锚点式补丁**：mpv 内置 OSC 只能在进度条画章节刻度线，无法按任意区间着色，因此以「代码特征锚定」给 osc.lua 打补丁。每个锚点必须在基线中唯一，否则整体放弃并回退内置 OSC —— 这样 mpv 升级不会让播放器变砖
- **弹幕用 stdlib 自实现**：不引入 `yt-dlp-danmaku`/`biliass`。原因：本项目的 `yt-dlp.exe` 是冻结版，内嵌 Python 3.10，而 pip 装的 biliass 是 cp311 编译扩展，ABI 不匹配永远 import 不进去；且 biliass 为 GPLv3
- **弹幕响应要解 deflate**：端点是裸 deflate（无 zlib 头），须 `zlib.decompress(raw, -15)`
- **弹幕 XML 需自行排序**：B 站返回的顺序不是按时间的，直接按输入顺序分配轨道会把保留率压到 27.8%
- **弹幕字号按 1080p 基准缩放**：B 站的 `size` 字段是为 1920×1080 设计的绝对像素，直接当 ASS 字号用会让 4K 弹幕只有 1.2% 屏高
- **次字幕轨要关 ass-override**：mpv 的 `secondary-sub-ass-override` 默认为 `strip`，会把原生字幕的 ASS 样式整段丢弃（字幕变小号白字并跑到顶部）。必须显式设为 `no`
- **字幕位置按比例**：ASS 的 `MarginV` 是 PlayRes 像素，写死会在不同分辨率下观感差异巨大；改为 `height × position_ratio`，跨分辨率一致
- **缓存名带样式指纹**：弹幕与字幕的 ASS 缓存文件名都含样式哈希，改字号/位置后自动重新生成，不会命中旧缓存

## 测试

```bash
python -m unittest discover -s legacy/tests -t .
python _verify_sponsor_servers.py  # 离线：清单、查询、选服、回退、超时和迁移
python _verify_settings.py         # 两种主题、卡片点击、复制/重测、保存与回读
python _verify_theme.py
python _verify_integration.py      # 需要本机已配置 B 站账号
python _verify_playback_chain.py BV12nSczHEFQ  # 联网，需要有效登录状态
```

三处**真实 mpv 校验**不可省略（纯文本断言抓不到这些）：

- `TestLuaScriptParses` — 用真实 mpv 加载 SponsorBlock 跳过脚本
- `TestPatchedOscParsesInMpv` / `TestColoredBarsActuallyRender` — 加载补丁版 OSC 并**断言彩色像素真的出现在进度条上**
- `TestDanmakuRendersInMpv` — 渲染弹幕 ASS 并断言弹幕像素出现

这些检查存在的理由都是踩过的坑：`end` 是 Lua 保留字（须写 `s["end"]`）；
`assdraw.new_event()` 产生的 ASS 新事件行**不继承 `\pos`**（色块必须用独立 ass 对象）；
`element.name` 在 mpv OSC 里恒为 nil（选择器须用 `element.type == "slider"`）。
只有让 mpv 真正渲染、并对像素做断言，才会暴露这类静默失败。

## 敏感信息声明

仓库不含任何账号凭证。B 站 SESSDATA 通过本地 `.env` 文件提供（已在 .gitignore 中排除），请勿提交。
`legacy/tests/` 与源码中不包含任何真实 Cookie；弹幕/字幕/SponsorBlock 的测试均使用合成数据或公开接口。

## 第三方组件与许可

| 组件 | 位置 | 许可 |
|------|------|------|
| `osc_base.lua` | `legacy/osc_base.lua` | 取自 mpv 的 `player/lua/osc.lua`（mpv 项目为 LGPLv2.1+ / GPLv2+），commit `af9c81fa1`，仅作运行时打补丁的基线 |
| mpv | `mpv-portable/mpv.exe` | 由 Releases 单独分发，**不在本仓库中** |
| yt-dlp | `mpv-portable/yt-dlp.exe` | 由 Releases 单独分发，**不在本仓库中** |
| BilibiliSponsorBlock 数据 | [社区节点清单](https://github.com/BilibiliSponsorBlock/server_list) | 调用公开 API，随包附带 v4 清单快照 |

本仓库**未**引入 `biliass` / `yt-dlp-danmaku`（详见「关键设计」）。
本仓库自身尚未声明 LICENSE。

## 环境要求

- Windows 10/11（x64）
- 运行时：mpv ≥ 0.36（推荐 0.41，需支持 `profile-cond` 与 Lua scripting）、yt-dlp
- 开发：Python 3.10+、PyInstaller
