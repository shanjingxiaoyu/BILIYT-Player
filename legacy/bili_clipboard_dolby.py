#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
bili_clipboard_dolby.py — BiliYTPlayer 后端核心库（由 bili_yt_player.pyw 调用）

职责：B 站 API 鉴权（扫码登录 / WBI 签名）→ DASH 流提取与优选 →
  构造参数唤起 mpv 播放；经 MPV 命名管道 IPC 实现切集与自动连播。

不挑终端——UWP 客户端、Edge/Chrome 网页、微信/QQ 别人发的链接，复制即播。
"""

import sys
assert sys.version_info >= (3, 10), "需要 Python 3.10+"

import os
import sys
import re
import time
import json
import socket
import hashlib
import threading
import subprocess
import urllib.parse
from collections import deque
from functools import reduce
from pathlib import Path
from shutil import which

# ---- subprocess helpers: hide console window on Windows (no flashing cmd) ----
def _popen_silent(*args, **kwargs):
    """Popen with hidden console on Windows."""
    if sys.platform == "win32":
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = subprocess.SW_HIDE
        kwargs.setdefault("startupinfo", si)
        kwargs.setdefault("creationflags", subprocess.CREATE_NO_WINDOW)
    return subprocess.Popen(*args, **kwargs)

def _run_silent(*args, **kwargs):
    """subprocess.run with hidden console on Windows."""
    if sys.platform == "win32":
        si = subprocess.STARTUPINFO()
        si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        si.wShowWindow = subprocess.SW_HIDE
        kwargs.setdefault("startupinfo", si)
        kwargs.setdefault("creationflags", subprocess.CREATE_NO_WINDOW)
    return subprocess.run(*args, **kwargs)

# ---- PyInstaller --windowed 模式下 sys.stdout/stderr 为 None，任何 print() 都会崩溃 ----
if sys.stdout is None:
    sys.stdout = open(os.devnull, "w")
if sys.stderr is None:
    sys.stderr = open(os.devnull, "w")

# 强制 UTF-8 编码,避免标题中的特殊字符(如 ®)触发 GBK 编码崩溃
for _fh in (sys.stdout, sys.stderr):
    try:
        _fh.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, OSError):
        pass

# ============================================================================
# 0. 自检 & 自动安装依赖
# ============================================================================

# 配置目录：优先使用 %APPDATA%，确保 exe 放在 Program Files 等受限目录时也有写权限
if getattr(sys, "frozen", False):
    _exe_dir = Path(sys.executable).resolve().parent
else:
    _exe_dir = Path(__file__).resolve().parent
_CONFIG_DIR = Path(os.environ.get("APPDATA", str(_exe_dir))) / "BiliYTPlayer"
_CONFIG_DIR.mkdir(parents=True, exist_ok=True)
ENV_PATH = _CONFIG_DIR / ".env"

def _install(pkg, imp=None):
    if imp is None:
        imp = pkg
    try:
        __import__(imp.replace("-", "_"))
    except ImportError:
        print(f"[*] 安装缺失依赖: {pkg} …")
        _run_silent(
            [sys.executable, "-m", "pip", "install", pkg],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        print(f"[+] {pkg} 安装完成。")


# PyInstaller 打包后依赖已随 exe bundle，无需（也无法）pip install
if not getattr(sys, "frozen", False):
    _install("requests")
    _install("python-dotenv", "dotenv")
    _install("pyperclip")
    _install("qrcode")


import requests  # noqa: E402
import app_log  # noqa: E402  本地开发日志开关（打包 exe 自动静默）


# ============================================================================
# 1. 常量 / 配置
# ============================================================================

UA = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36"
)
REFERER = "https://www.bilibili.com"
COMMON_HEADERS = {
    "User-Agent": UA,
    "Referer": REFERER,
    "Origin": "https://www.bilibili.com",
}

MIXIN_KEY_ENC_TAB = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35,
    27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38, 41, 13,
    37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4,
    22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
]

# 视频编码权重：仅作同分辨率、码率接近时的决胜手（AV1>HEVC>AVC）。
# 注意：不再是绝对优先。2026-10-22 实测 B 站 4K 档给 AVC 的码率是 AV1 的
# 2.2~3.3 倍（9273/3333/2784kbps 等三组数据），AV1 的效率优势补不回 3 倍
# 码率差，码率优先才是画质最高。详见 git log。
CODEC_WEIGHT = {13: 3, 12: 2, 7: 1}



# ============================================================================
# 2. SESSDATA 读取（QR 扫码登录，替代手工凭证）
# ============================================================================

def qr_login_sessdata(emit=None, draw_qr=None, on_status=None,
                      cancel=None, timeout: float = 180) -> str | None:
    """B 站官方扫码登录。

    流程:
      generate 申请二维码 → 终端 ASCII 二维码（可同时交给 GUI 绘制）→
      轮询 poll 直到授权成功 → 从 Set-Cookie 提取 SESSDATA → 保存到 .env。

    参数:
      emit:      日志回调（GUI 传入 self._log，终端走 print）
      draw_qr:   二维码矩阵回调 (matrix)，GUI 用它绘制 Canvas
      on_status: 状态文案回调（"请扫码"/"已扫码待确认"/"成功"）
      cancel:    threading.Event，置位则中止轮询（GUI 取消按钮）
      timeout:   轮询超时秒数

    返回 SESSDATA 或 None（失败/取消/超时）。
    """
    import qrcode as _qrcode  # noqa: E402 — 懒加载，纯终端场景也可用

    def _emit(msg):
        if emit:
            try:
                emit(msg)
            except Exception:
                pass
        print(msg, flush=True)

    # 1) 申请二维码
    _emit("[*] 正在申请 B 站登录二维码…")
    try:
        gen_header, gen_body = _fast_https_request(
            "passport.bilibili.com",
            "/x/passport-login/web/qrcode/generate",
            timeout=10,
        )
    except Exception as e:
        _emit(f"[!] 二维码申请失败: {e}")
        return None

    try:
        gen = json.loads(gen_body)
    except Exception:
        _emit("[!] 二维码接口返回异常")
        return None

    if gen.get("code") != 0:
        _emit(f"[!] 二维码申请失败: {gen.get('message')}")
        return None

    qr_url = gen["data"]["url"]
    qr_key = gen["data"]["qrcode_key"]

    # 提取 generate 的 Set-Cookie（buvid3 等，poll 需要携带）
    cookie_str = ""
    for m in re.finditer(r"^Set-Cookie:\s*([^;]+)=([^;]+)", gen_header, re.I | re.M):
        if m.group(1).strip().lower() == "buvid3":
            cookie_str = f"{m.group(1)}={m.group(2)}"
            break

    # 2) 展示二维码（终端 ASCII + 可选 GUI 绘制）
    qr = _qrcode.QRCode(border=1)
    qr.add_data(qr_url)
    qr.make(fit=True)

    _emit("[*] 请用 B 站 App 扫码登录：")
    try:
        qr.print_ascii(invert=True)  # 终端 ASCII 二维码
    except Exception:
        pass
    if draw_qr:
        try:
            draw_qr(qr.modules)
        except Exception:
            pass
    if on_status:
        try:
            on_status("请用 B 站 App 扫码登录")
        except Exception:
            pass

    # 3) 轮询 poll 直到授权成功
    poll_path = "/x/passport-login/web/qrcode/poll?qrcode_key=" + qr_key
    deadline = time.time() + timeout

    while time.time() < deadline:
        if cancel is not None and cancel.is_set():
            _emit("[!] 已取消扫码登录。")
            return None

        try:
            poll_header, poll_body = _fast_https_request(
                "passport.bilibili.com", poll_path,
                cookie=cookie_str, timeout=10,
            )
            pj = json.loads(poll_body)
        except Exception as e:
            _emit(f"[!] poll 请求失败: {e}，重试…")
            time.sleep(2)
            continue

        data = pj.get("data") or {}
        code = data.get("code", -1)

        if code == 0:  # 登录成功
            # 从 Set-Cookie 提取 SESSDATA
            sessdata = ""
            for m in re.finditer(r"^Set-Cookie:\s*SESSDATA=([^;]+)", poll_header, re.I | re.M):
                sessdata = m.group(1)
                break
            if not sessdata:
                # 兜底：部分网关把 SESSDATA 放在 data.url 的 query 里
                m = re.search(r"[?&]SESSDATA=([^;&]+)", data.get("url", ""))
                if m:
                    sessdata = m.group(1)

            if not sessdata:
                _emit("[!] 登录成功但未解析到 SESSDATA，请重试。")
                return None

            ENV_PATH.write_text(
                "# B 站登录态 Cookie — 扫码登录自动保存，请勿分享。\n"
                "SESSDATA=" + sessdata + "\n",
                encoding="utf-8",
            )
            _emit("[+] 扫码登录成功，SESSDATA 已保存到 .env。")
            if on_status:
                try:
                    on_status("登录成功！")
                except Exception:
                    pass
            return sessdata

        elif code == 86038:  # 二维码失效
            _emit("[!] 二维码已失效，请重新运行程序再扫一次。")
            return None
        elif code == 86090:  # 已扫码，待确认
            if on_status:
                try:
                    on_status("已扫码，请在手机上确认…")
                except Exception:
                    pass
            _emit("[*] 已扫码，请在手机上点击确认…")
        elif code == 86101:  # 未扫码
            pass  # 继续轮询，不刷屏

        time.sleep(2)

    _emit("[!] 扫码超时。")
    return None


# ============================================================================
# 3. 播放器检测（只找 mpv.exe：便携版 > 独立安装版 > PATH）
# ============================================================================

def find_player():
    """多级探测 mpv。优先级: 自带便携版 > 独立安装版 > PATH。
       返回 mpv.exe 绝对路径,找不到返 None。
    """
    drives = ["C:", "D:", "E:"]

    # ---- 0. 最高优先: 自带便携版 mpv (开箱即用) ----
    bundled = _exe_dir / "mpv-portable" / "mpv.exe"
    if bundled.is_file():
        return str(bundled)

    # ---- 1. 独立安装的 mpv（最新稳定版） ----
    # winget 安装路径
    standalone_mpv_paths = [
        os.path.join(d + os.sep, "Program Files", "MPV Player", "mpv.exe")
        for d in drives
    ] + [
        os.path.join(d + os.sep, "Program Files (x86)", "MPV Player", "mpv.exe")
        for d in drives
    ] + [
        os.path.join(d + os.sep, "Program Files", "mpv", "mpv.exe")
        for d in drives
    ]
    for p in standalone_mpv_paths:
        if os.path.isfile(p):
            return p

    # PATH 中的 mpv（可能是 winget/scoop/choco 安装的）
    mpv_in_path = which("mpv")
    if mpv_in_path and os.path.isfile(mpv_in_path):
        if os.path.basename(mpv_in_path).lower() == "mpv.exe":
            return mpv_in_path

    return None


# ============================================================================
# 4. WBI 动态签名
# ============================================================================

def _mixin_key(orig: str) -> str:
    return reduce(lambda s, i: s + orig[i], MIXIN_KEY_ENC_TAB, "")[:32]


class _FastBiliSession:
    """山寨 requests.Session —— 绕过 urllib3 代理探测，裸 socket 直连 B站。
       提供 .get() 和 .cookies 接口，与 requests.Session 完全兼容。"""
    def __init__(self):
        self._cookies: dict[str, str] = {}

    def get(self, url: str, params: dict = None, headers: dict = None, timeout=None):
        """模拟 requests.Session.get()，返回有 .json() 和 .raise_for_status() 的对象。"""
        from urllib.parse import urlencode
        path = url.split(".com", 1)[1] if ".com" in url else url
        if params:
            path += "?" + urlencode(params)
        # timeout 必须透传：调用方（playurl=15s 等）的预算曾经被静默丢弃
        return _FastResponse(_fast_bili_api(
            path, self._cookies.get("SESSDATA", ""), headers or {},
            timeout=timeout if timeout else 10,
        ))

    @property
    def cookies(self):
        return self

    def set(self, key, value, domain=None):
        self._cookies[key] = value


class _FastResponse:
    """山寨 requests.Response —— 提供 .json() 和 .raise_for_status()。"""
    def __init__(self, data: dict):
        self._data = data

    def json(self):
        return self._data

    def raise_for_status(self):
        pass  # API 错误码由各调用方自行判断


def _fast_https_request(host: str, path: str, cookie: str = "",
                        extra_headers: dict = None, timeout: float = 10,
                        retries: int = 1) -> tuple[str, bytes]:
    """裸 socket HTTPS GET —— 绕过 urllib3/requests 的代理探测开销。
       支持任意 host（api.bilibili.com / passport.bilibili.com 等）。
       返回 (header_text, body_bytes)：header_text 完整保留，调用方可用
       正则提取 Set-Cookie（扫码登录需要）等头字段。
       本机 requests 库有链路问题（24s），裸 socket 100ms。

       超时语义（2026-10-19 修）：连接/读取 stall 一律抛 TimeoutError，
       不再静默返回截断 body（截断会让 json.loads 报难懂的错）。
       瞬时 stall 自动重试 retries 次；连接失败时轮换 getaddrinfo 地址。
    """
    import socket, ssl, time as _time

    last_err = None
    for attempt in range(retries + 1):
        try:
            return _fast_https_once(host, path, cookie, extra_headers, timeout)
        except (socket.timeout, TimeoutError) as e:
            last_err = e
            continue
    raise TimeoutError(f"B站 API 请求超时（{timeout}s × {retries + 1} 次）: {host}")


def _fast_https_once(host: str, path: str, cookie: str = "",
                     extra_headers: dict = None, timeout: float = 10) -> tuple[str, bytes]:
    import socket, ssl, time as _time

    port = 443
    deadline = _time.monotonic() + timeout  # 总体超时，防止慢速 trickle 累积

    # DNS + TCP（连接失败/超时时轮换地址，避开偶发的坏 IP）
    addrs = socket.getaddrinfo(host, port, socket.AF_INET, socket.SOCK_STREAM)
    sock = None
    last_connect_err = None
    for addr in addrs[:3]:
        try:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.settimeout(timeout)
            sock.connect(addr[4])
            break
        except (socket.timeout, TimeoutError):
            last_connect_err = TimeoutError(f"连接 {host} 超时")
            sock.close()
            sock = None
        except OSError as e:
            last_connect_err = e
            sock.close()
            sock = None
    if sock is None:
        raise last_connect_err or OSError(f"无法连接 {host}")

    try:
        # TLS
        tls = None
        ctx = ssl.create_default_context()
        tls = ctx.wrap_socket(sock, server_hostname=host)

        # HTTP GET
        extra = ""
        if extra_headers:
            for k, v in extra_headers.items():
                extra += f"{k}: {v}\r\n"
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}\r\n"
            f"User-Agent: {UA}\r\n"
            + extra +
            "Accept: application/json\r\n"
            + (f"Cookie: {cookie}\r\n" if cookie else "") +
            "Connection: close\r\n"
            "\r\n"
        ).encode()
        tls.sendall(req)

        # 读响应（带总体超时）
        data = b""
        while True:
            remaining = deadline - _time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"读取 {host} 响应超时")
            tls.settimeout(remaining)
            chunk = tls.recv(8192)
            if not chunk:
                break
            data += chunk
    finally:
        try:
            tls.close()
        except Exception:
            pass

    # 解析 body（支持 chunked transfer-encoding）
    header_end = data.find(b"\r\n\r\n")
    if header_end == -1:
        raise RuntimeError("HTTP 响应格式异常")

    header_text = data[:header_end].decode("utf-8", errors="replace")
    body = data[header_end + 4:]

    if not body:
        raise RuntimeError("HTTP 响应无响应体")

    if "chunked" in header_text.lower():
        # decode chunked encoding: <hex-size>\r\n<data>\r\n ... 0\r\n\r\n
        decoded = b""
        pos = 0
        while pos < len(body):
            line_end = body.find(b"\r\n", pos)
            if line_end == -1:
                break
            chunk_size = int(body[pos:line_end], 16)
            if chunk_size == 0:
                break
            pos = line_end + 2
            decoded += body[pos:pos + chunk_size]
            pos += chunk_size + 2  # skip \r\n after data
        body = decoded

    return header_text, body


def _fast_bili_api(path: str, sessdata: str = "", extra_headers: dict = None,
                   timeout: float = 10) -> dict:
    """裸 socket HTTPS 请求 —— 绕过 urllib3/requests 的代理探测开销。
       本机 requests 库有链路问题（24s），裸 socket 100ms。仅用于 B站 API。
       保留原签名/原返回类型（dict），所有调用方无需改动。
    """
    header_text, body = _fast_https_request(
        "api.bilibili.com", path,
        cookie=f"SESSDATA={sessdata}" if sessdata else "",
        extra_headers=extra_headers,
        timeout=timeout,
    )
    return json.loads(body)


class SessdataInvalid(RuntimeError):
    """SESSDATA 缺失/过期/无效（nav API 返回非 0）。仅此异常触发扫码重登，
    网络类异常不得删除 .env——否则一次抖动就弄丢有效登录态。"""


def init_bili_session(sessdata: str) -> tuple:
    """初始化 B 站会话：单次 nav API 同时完成 SESSDATA 验证 + WBI 签名密钥获取。"""
    # 裸 socket 直连 B站，绕过本机 requests 库的代理探测开销（24s → 0.1s）
    j = _fast_bili_api("/x/web-interface/nav", sessdata)

    if j.get("code") != 0:
        raise SessdataInvalid(
            f"SESSDATA 过期或无效 (code={j.get('code')}): {j.get('message', 'unknown')}"
        )

    # 提取 WBI 签名密钥
    d = j["data"]["wbi_img"]
    img_key = d["img_url"].rsplit("/", 1)[-1].split(".")[0]
    sub_key = d["sub_url"].rsplit("/", 1)[-1].split(".")[0]

    # 创建快速 Session（裸 socket，绕过本机 requests 库的链路问题）
    session = _FastBiliSession()
    session.cookies.set("SESSDATA", sessdata, domain=".bilibili.com")

    return session, img_key, sub_key


def enc_wbi(params: dict, img_key: str, sub_key: str) -> dict:
    mixin = _mixin_key(img_key + sub_key)
    params = dict(params)
    params["wts"] = str(int(time.time()))
    params = dict(sorted(params.items()))
    params = {
        k: "".join(c for c in str(v) if c not in "!'()*")
        for k, v in params.items()
    }
    qs = urllib.parse.urlencode(params)
    w_rid = hashlib.md5((qs + mixin).encode()).hexdigest()
    params["w_rid"] = w_rid
    return params


# ============================================================================
# 5. 视频信息 & playurl 解析
# ============================================================================

def resolve_episode(session: requests.Session, ep_id: int) -> tuple[str, int, str]:
    """通过 EP(番剧/电影) ID 获取 bvid, cid, title。
       返回 (bvid, cid, full_title)。
    """
    resp = session.get(
        "https://api.bilibili.com/pgc/view/web/season",
        params={"ep_id": ep_id},
        headers=COMMON_HEADERS,
        timeout=10,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(f"获取番剧信息失败: {j.get('message')}")
    result = j["result"]
    season_title = result.get("season_title", "") or result.get("title", "")
    for ep in result.get("episodes", []):
        if ep.get("id") == ep_id:
            bvid = ep["bvid"]
            cid = ep["cid"]
            ep_title = ep.get("long_title") or ep.get("share_copy", "") or f"第{ep.get('title','?')}集"
            full_title = f"{season_title} - {ep_title}" if season_title else ep_title
            return bvid, int(cid), full_title
    raise RuntimeError(f"未找到 EP {ep_id}")

def resolve_ss(session: requests.Session, ss_id: int) -> tuple[str, int, str]:
    """通过 SS(番剧合集) ID 获取第一个 EP 的 bvid, cid, title。
       返回 (bvid, cid, full_title)。"""
    resp = session.get(
        "https://api.bilibili.com/pgc/view/web/season",
        params={"season_id": ss_id},
        headers=COMMON_HEADERS,
        timeout=10,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(f"获取番剧合集失败: {j.get('message')}")
    result = j["result"]
    season_title = result.get("season_title", "") or result.get("title", "")
    episodes = result.get("episodes", [])
    if not episodes:
        raise RuntimeError("该合集下没有剧集")
    first_ep = episodes[0]
    return first_ep["bvid"], int(first_ep["cid"]), f"{season_title} - {first_ep.get('long_title') or first_ep.get('share_copy','') or '第' + str(first_ep.get('title', '?')) + '集'}"

def resolve_md(session: requests.Session, md_id: int) -> tuple[str, int, str]:
    """通过 MD(媒体详情页) ID 获取第一个 EP 的 bvid, cid, title。
       返回 (bvid, cid, full_title)。"""
    resp = session.get(
        "https://api.bilibili.com/pgc/review/user",
        params={"media_id": md_id},
        headers=COMMON_HEADERS,
        timeout=10,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(f"获取媒体信息失败: {j.get('message')}")
    result = j["result"]
    media_title = result.get("media", {}).get("title", "") or result.get("title", "")
    episodes = result.get("media", {}).get("episodes", []) or result.get("episodes", [])
    if not episodes:
        raise RuntimeError("该媒体页下没有剧集")
    first_ep = episodes[0]
    return first_ep["bvid"], int(first_ep["cid"]), f"{media_title} - {first_ep.get('long_title') or first_ep.get('share_copy','') or '第' + str(first_ep.get('title', '?')) + '集'}"

def get_cid_and_title(session: requests.Session, bvid: str, p: int = 1) -> tuple[int, str]:
    """获取分 P 视频的真实 cid 与组合标题。

    请求 /x/web-interface/view 后遍历 data.pages 匹配 page == p，
    返回对应分 P 的 cid 与标题：
      - 单 P 视频:        (cid, 原标题)
      - 多 P 且 p 命中:    (cid, 原标题 - P{p} {part})
      - 多 P 且 p 越界:    回退到第 1 P，标题标 P1
    """
    resp = session.get(
        "https://api.bilibili.com/x/web-interface/view",
        params={"bvid": bvid},
        headers=COMMON_HEADERS,
        timeout=10,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(f"获取视频信息失败: {j.get('message')}")
    data = j["data"]
    base_title = data.get("title", bvid)
    pages = data.get("pages") or []

    if not pages:
        return int(data["cid"]), base_title

    # 遍历 pages 匹配目标分 P
    target = None
    for pg in pages:
        if pg.get("page") == p:
            target = pg
            break
    if target is None:
        target = pages[0]  # 越界回退到第 1 P
        p = target.get("page", 1)

    cid = int(target["cid"])
    part = (target.get("part") or "").strip()

    if len(pages) > 1:
        title = f"{base_title} - P{p} {part}".rstrip() if part else f"{base_title} - P{p}"
    else:
        title = base_title

    return cid, title


def get_playurl(session: requests.Session, bvid: str, cid: int,
                img_key: str, sub_key: str) -> dict:
    params = {
        "bvid": bvid, "cid": cid,
        "qn": 126, "fnver": 0, "fnval": 4048, "fourk": 1,
    }
    signed = enc_wbi(params, img_key, sub_key)
    resp = session.get(
        "https://api.bilibili.com/x/player/wbi/playurl",
        params=signed,
        headers=COMMON_HEADERS,
        timeout=15,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(f"playurl 失败: {j.get('message')} (code={j.get('code')})")
    data = j.get("data")
    if not data:
        raise RuntimeError("playurl data 为空，该视频可能需大会员或受地区/版权限制")
    return data


def _stream_url(item) -> str | None:
    """从 DASH 流对象提取播放 URL，兼容驼峰(baseUrl/backupUrl)与下划线(base_url/backup_url)。
    B 站不同接口/不同时段返回的字段命名不一致，双写兼容避免音轨丢失。"""
    if not item:
        return None
    url = item.get("baseUrl") or item.get("base_url")
    if url:
        return url
    backups = item.get("backupUrl") or item.get("backup_url") or []
    return backups[0] if backups else None


def pick_dolby_streams(dash: dict):
    """提取视频/音频流 —— 画质为先，AV1 绝对优先。

    视频流: 按 (分辨率 id, bandwidth 码率, CODEC_WEIGHT 编码权重) 联合降序取首条。
            codecid 13=AV1 极清 > 12=HEVC/H.265 > 7=AVC/H.264。
            杜比视界仅作备选（易黑屏，无普通流时才用）。
    音频流: 杜比全景声 > FLAC 无损 > 最高码率普通音频。
    返回 (video_url, audio_url, vdesc, adesc)。
    """
    video_url = audio_url = None
    vdesc = adesc = ""

    dolby = dash.get("dolby") or {}

    # ── 视频流：联合降序 (id, bandwidth, codec_weight) —— 码率优先 ──
    vids = dash.get("video") or []
    if vids:
        best = sorted(
            vids,
            key=lambda x: (
                x.get("id", 0),
                x.get("bandwidth", 0),
                CODEC_WEIGHT.get(x.get("codecid"), 0),
            ),
            reverse=True,
        )[0]
        video_url = _stream_url(best)
        codecid = best.get("codecid")
        codec_label = {13: "AV1 极清", 12: "HEVC/H.265", 7: "AVC/H.264"}.get(
            codecid, f"codec{codecid}"
        )
        vdesc = f"{codec_label} id={best.get('id')} {best.get('codecs', '?')}"

    # ── 杜比视界视频仅作备选（易导致黑屏，不推荐自动使用）──
    if not video_url:
        dv = dolby.get("video")
        if dv:
            video_url = _stream_url(dv[0])
            vdesc = "杜比视界(Dolby Vision) [兼容性警告]"

    # ── 音频流：杜比全景声 > FLAC 无损 > 最高码率 ──
    da = dolby.get("audio")
    if da:
        audio_url = _stream_url(da[0])
        adesc = "杜比全景声(Dolby Atmos/E-AC-3)"
    else:
        flac = dash.get("flac") or {}
        fa = flac.get("audio")
        if fa:
            audio_url = _stream_url(fa)
            adesc = "FLAC 无损"
        else:
            auds = dash.get("audio") or []
            if auds:
                best = sorted(auds, key=lambda x: x.get("bandwidth", 0), reverse=True)[0]
                audio_url = _stream_url(best)
                adesc = f"普通音频 id={best.get('id')} {best.get('codecs', '?')}"

    # 起播/切集前的调试打印：确认音频流 URL 是否提取成功
    if not audio_url:
        print("[Debug] 警告: 未提取到音频流 URL（可能是音频字段缺失/不支持杜比）", flush=True)
    else:
        print(f"[Debug] 提取到的音频流 URL: {audio_url[:120]}", flush=True)

    return video_url, audio_url, vdesc, adesc


# ============================================================================
# 5.5 剧集列表 & MPV IPC 切集（Ctrl+←/→ 前后切集 + 播完自动下一集）
# ============================================================================

# MPV IPC 命名管道（--input-ipc-server=\\.\pipe\bili-mpv-ipc）
# 注意：mpv 的 input-ipc-server 类型标注为 [file]（Windows 用命名管道），
#       不支持 tcp:// 前缀。Python 端用 ctypes 调 kernel32 直连，零额外依赖。
IPC_PIPE = r"\\.\pipe\bili-mpv-ipc"

# 会话级剧集状态：供 IPC 后台线程切集使用
_EPISODE_STATE = {
    "episodes": [],   # [{bvid, cid, title}, ...] 按播放顺序
    "index": -1,      # 当前播放索引
    "ctx": None,      # dict(session, img_key, sub_key, sessdata)
    "gen": 0,         # 代次号：每次设置/清空剧集 +1，切集中途发现变了就作废
}
# _STATE_LOCK：短锁，只保护状态读写，持锁期间绝不做网络请求。
# _SWITCH_LOCK：切集互斥，非阻塞获取——已有切集在进行时，新请求直接忽略，
#               避免自动连播与 Ctrl+←/→ 撞车导致连跳两集。
_STATE_LOCK = threading.Lock()
_SWITCH_LOCK = threading.Lock()
_IPC_THREAD = None   # 后台 IPC 监听线程（end-file 事件）
_SIGNAL_THREAD = None  # 后台信号文件轮询线程（Lua 切集键）


# ---- Windows 命名管道客户端（ctypes，零额外依赖）----
def _pipe_open(timeout_ms: int = 3000):
    """打开 MPV 命名管道。成功返回句柄，失败返回 None。"""
    import ctypes
    from ctypes import wintypes

    GENERIC_READ = 0x80000000
    GENERIC_WRITE = 0x40000000
    OPEN_EXISTING = 3

    k32 = ctypes.windll.kernel32
    k32.WaitNamedPipeW.restype = wintypes.BOOL
    k32.WaitNamedPipeW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD]
    if not k32.WaitNamedPipeW(IPC_PIPE, timeout_ms):
        return None

    k32.CreateFileW.restype = wintypes.HANDLE
    k32.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
                                ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD,
                                wintypes.HANDLE]
    # 注意：restype=c_void_p 时 ctypes 把返回值自动转成 Python int
    # （无效句柄为 2**64-1 = 无符号 -1），不能再用 .value
    h = k32.CreateFileW(IPC_PIPE, GENERIC_READ | GENERIC_WRITE, 0, None,
                        OPEN_EXISTING, 0, None)
    if not h or h == 0xFFFFFFFFFFFFFFFF or h == 0xFFFFFFFF:
        return None

    # 切换到消息读取模式，保证一次 ReadFile 拿一条完整 JSON 消息
    k32.SetNamedPipeHandleState.restype = wintypes.BOOL
    k32.SetNamedPipeHandleState.argtypes = [wintypes.HANDLE,
                                            ctypes.POINTER(wintypes.DWORD),
                                            ctypes.c_void_p, ctypes.c_void_p]
    mode = wintypes.DWORD(0x2)  # PIPE_READMODE_MESSAGE
    k32.SetNamedPipeHandleState(h, ctypes.byref(mode), None, None)
    return h


def _pipe_write(h, data: bytes) -> bool:
    import ctypes
    from ctypes import wintypes
    k32 = ctypes.windll.kernel32
    k32.WriteFile.restype = wintypes.BOOL
    k32.WriteFile.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
                              ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p]
    written = wintypes.DWORD()
    ok = k32.WriteFile(h, data, len(data), ctypes.byref(written), None)
    return bool(ok)


def _pipe_read_message(h, buf_size: int = 65536):
    """阻塞读一条消息。管道断开返回 b""，读取错误返回 None。"""
    import ctypes
    from ctypes import wintypes
    k32 = ctypes.windll.kernel32
    k32.ReadFile.restype = wintypes.BOOL
    k32.ReadFile.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
                             ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p]
    buf = ctypes.create_string_buffer(buf_size)
    read = wintypes.DWORD()
    ok = k32.ReadFile(h, buf, buf_size, ctypes.byref(read), None)
    if not ok:
        return None
    return buf.raw[:read.value]


def _pipe_close(h):
    import ctypes
    from ctypes import wintypes
    ctypes.windll.kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    ctypes.windll.kernel32.CloseHandle(h)


def fetch_episode_list(session, source_type: str, source_id) -> list[dict]:
    """获取剧集列表（按播放顺序）。

    source_type: 'bili'（BV 分 P）| 'ep'（番剧单集）| 'ss'（番剧合集）
    返回 [{bvid, cid, title}, ...]
    """
    eps: list[dict] = []

    if source_type == "bili":
        resp = session.get(
            "https://api.bilibili.com/x/web-interface/view",
            params={"bvid": source_id}, headers=COMMON_HEADERS, timeout=10,
        )
        resp.raise_for_status()
        j = resp.json()
        if j.get("code") != 0:
            raise RuntimeError(f"获取视频信息失败: {j.get('message')}")
        data = j["data"]
        base = data.get("title", str(source_id))
        pages = data.get("pages") or []
        for pg in pages:
            part = (pg.get("part") or "").strip()
            if len(pages) > 1:
                t = f"{base} - P{pg.get('page')} {part}".rstrip()
            else:
                t = base
            eps.append({"bvid": str(source_id), "cid": int(pg["cid"]), "title": t})

    elif source_type in ("ep", "ss"):
        params = {"ep_id": source_id} if source_type == "ep" else {"season_id": source_id}
        resp = session.get(
            "https://api.bilibili.com/pgc/view/web/season",
            params=params, headers=COMMON_HEADERS, timeout=10,
        )
        resp.raise_for_status()
        j = resp.json()
        if j.get("code") != 0:
            raise RuntimeError(f"获取番剧信息失败: {j.get('message')}")
        result = j["result"]
        season_title = result.get("season_title") or result.get("title") or ""
        for ep in result.get("episodes", []):
            ep_t = (ep.get("long_title") or ep.get("share_copy")
                    or f"第{ep.get('title', '?')}集")
            eps.append({
                "bvid": ep["bvid"], "cid": int(ep["cid"]),
                "title": f"{season_title} - {ep_t}" if season_title else ep_t,
            })

    return eps


def set_episode_state(episodes: list, index: int, ctx: dict):
    """记录当前剧集列表与播放上下文（IPC 切集线程消费）。"""
    with _STATE_LOCK:
        _EPISODE_STATE["episodes"] = episodes or []
        _EPISODE_STATE["index"] = index if 0 <= index < len(episodes or []) else 0
        _EPISODE_STATE["ctx"] = ctx
        _EPISODE_STATE["gen"] += 1


def clear_episode_state():
    """清空剧集上下文（播 YouTube / 无剧集信息的页面前必须调用）。

    否则上一部 B 站视频的剧集列表还留着：新视频 EOF 或按 Ctrl+→ 时，
    会把"上一部视频的下一集"加载进来。gen+1 同时让正在途中的切集作废。
    """
    with _STATE_LOCK:
        _EPISODE_STATE["episodes"] = []
        _EPISODE_STATE["index"] = -1
        _EPISODE_STATE["ctx"] = None
        _EPISODE_STATE["gen"] += 1


def update_episode_ctx(fields: dict):
    """线程安全地更新切集上下文（重新登录后同步新 session）；无上下文则忽略。"""
    with _STATE_LOCK:
        ctx = _EPISODE_STATE.get("ctx")
        if ctx:
            ctx.update(fields)


# ---- MPV IPC 客户端（Windows 命名管道 JSON-RPC，ctypes 零依赖）----

def _ipc_send_cmd(cmd) -> bool:
    """临时连接 MPV 命名管道发送一条命令。成功返回 True。"""
    try:
        h = _pipe_open(timeout_ms=2000)
        if not h:
            return False
        try:
            payload = (json.dumps({"command": cmd}) + "\n").encode()
            return _pipe_write(h, payload)
        finally:
            _pipe_close(h)
    except Exception:
        return False


def _ipc_loadfile(video_url: str, audio_url: str | None, title: str,
                  gen: int | None = None) -> bool:
    """通过 IPC 无缝切流并挂载音频轨。

    实测结论（mpv 0.41 / win32 IPC）：
      - set_property("audio-file")  → 无效（audio-file 是 CLI option 非可写 property）
      - loadfile 的 options 参数    → 本构建整体不生效（连 start=1 都被忽略）
      - audio-add <url> auto       → ✅ 唯一运行时挂音频轨的有效途径
    切流后标题用 set_property force-media-title（可写 property）。
    """
    safe_title = (title or "").replace(",", "，")  # 逗号仅作显示安全
    _ipc_send_cmd(["set_property", "force-media-title", safe_title])
    if not _ipc_send_cmd(["loadfile", video_url, "replace"]):
        return False  # 管道不通：如实返回，调用方不得推进集数
    if audio_url:
        # 实测：loadfile 未完成时 audio-add 会被丢弃，必须等文件加载完成再挂音轨；
        # select flag 强制选中该音轨（auto 不会 selected，可能导致哑剧）
        time.sleep(1.0)
        # 这 1 秒内用户若复制了新链接（gen 变了），不能把旧音轨挂到新视频上
        if gen is not None and _EPISODE_STATE["gen"] != gen:
            return True
        _ipc_send_cmd(["audio-add", audio_url, "select"])
    # 切集后自动续播依赖 mpv.conf 的 keep-open-pause=no（EOF 只冻帧不暂停，
    # 暂停态不会被 loadfile 的新文件继承）。不要在这里补 set pause no——
    # 那会连用户手动暂停也一并恢复，抢用户的控制权。
    return True


def get_playurl_pgc(session: requests.Session, bvid: str, cid: int) -> dict:
    """番剧(PGC)播放地址。

    2026-10-19 实测：视频 API（/x/player/wbi/playurl）对番剧一律返回
    code=-404「啥都木有」，必须走 PGC 专用 API。免费账号通常只拿到渐进式
    durl（单文件音视频混合，常见 480p）；大会员才有 DASH 分离流。
    """
    params = {
        "bvid": bvid, "cid": cid,
        "qn": 126, "fnver": 0, "fnval": 4048, "fourk": 1,
    }
    resp = session.get(
        "https://api.bilibili.com/pgc/player/web/playurl",
        params=params,
        headers=COMMON_HEADERS,
        timeout=15,
    )
    resp.raise_for_status()
    j = resp.json()
    if j.get("code") != 0:
        raise RuntimeError(
            f"番剧 playurl 失败: {j.get('message')} (code={j.get('code')})")
    result = j.get("result") or {}
    if not (result.get("dash") or result.get("durl")):
        msg = result.get("message") or "该番剧需要大会员或所在地区不支持"
        raise RuntimeError(f"番剧无可用流: {msg}")
    return result


def pick_streams_from_result(result: dict):
    """从 playurl 结果提取流——兼容 DASH(result.dash) 与渐进式(result.durl)。

    返回 (video_url, audio_url|None, vdesc, adesc)。
    durl 是单文件混合流，audio_url 为 None（mpv 直接播，无需挂外部音轨）。
    """
    if result.get("dash"):
        return pick_dolby_streams(result["dash"])
    for d in result.get("durl") or []:
        url = d.get("url") or (d.get("backup_url") or [None])[0]
        if url:
            qmap = {126: "4K", 120: "4K", 112: "1080P+", 80: "1080P",
                    64: "720P", 32: "480P", 16: "360P"}
            q = result.get("quality")
            return url, None, qmap.get(q, f"qn{q}"), "内置音轨(渐进式)"
    raise RuntimeError("playurl 无可用流（dash/durl 均空）")


def _switch_episode(direction: int):
    """切到下一集(+1)/上一集(-1)。越界时保持原位。

    并发约束：自动连播（IPC 线程）与 Ctrl+←/→（信号线程）会同时调用本函数，
    用非阻塞互斥锁保证同一时刻只有一次切集在跑，其余直接忽略。
    取流等慢操作不持 _STATE_LOCK；起播前后用代次号 gen 核对——
    切集途中用户复制了新链接（gen 变了），本次切集作废，不污染新播放。
    """
    if not _SWITCH_LOCK.acquire(blocking=False):
        print("[*] 切集进行中，忽略本次请求。", flush=True)
        return
    try:
        with _STATE_LOCK:
            eps = list(_EPISODE_STATE.get("episodes") or [])
            idx = _EPISODE_STATE.get("index", -1)
            ctx = dict(_EPISODE_STATE.get("ctx") or {})
            gen = _EPISODE_STATE["gen"]
        if not eps or idx < 0:
            print("[*] 无剧集上下文，跳过切集。", flush=True)
            return

        target = idx + direction
        if target < 0 or target >= len(eps):
            edge = "开头" if direction < 0 else "末尾"
            print(f"[*] 已到{edge}，不切换。", flush=True)
            return

        ep = eps[target]
        try:
            if ctx.get("pgc"):
                # 番剧：PGC API（免费账号渐进式 durl，大会员 DASH）
                result = get_playurl_pgc(ctx["session"], ep["bvid"], ep["cid"])
                vurl, aurl, vd, ad = pick_streams_from_result(result)
            else:
                data = get_playurl(ctx["session"], ep["bvid"], ep["cid"],
                                   ctx["img_key"], ctx["sub_key"])
                vurl, aurl, vd, ad = pick_streams_from_result(data)
            if not vurl:
                print("[!] 该集无可播放视频流。", flush=True)
                return

            with _STATE_LOCK:
                stale = _EPISODE_STATE["gen"] != gen
            if stale:
                print("[*] 切集途中已切换到新内容，放弃本次切集。", flush=True)
                return

            if not _ipc_loadfile(vurl, aurl, ep["title"], gen=gen):
                print("[!] MPV IPC 连接失败，切集未生效。", flush=True)
                return

            with _STATE_LOCK:
                if _EPISODE_STATE["gen"] == gen:
                    _EPISODE_STATE["index"] = target
            print(f"[+] 已切{'下一' if direction > 0 else '上一'}集: "
                  f"{ep['title']} ({vd})", flush=True)
        except Exception as e:
            print(f"[!] 切集失败: {e}", flush=True)
    finally:
        _SWITCH_LOCK.release()


def _handle_mpv_event(ev: dict):
    """处理 MPV IPC 事件：自动连播。
    实测确认：keep-open=yes 下 end-file 事件不发送，必须 observe eof-reached
    属性（EOF 到达时变 true）。end-file 仅作补充兜底。"""
    etype = ev.get("event")

    # 主信号：eof-reached 属性变化为 true（自动切下一集）
    if etype == "property-change" and ev.get("id") == 2 and ev.get("data") is True:
        _switch_episode(+1)
        return

    # 补充兜底：end-file reason=eof（非 keep-open 或部分场景仍会发）
    if etype == "end-file" and ev.get("reason") == "eof":
        _switch_episode(+1)


def _mpv_ipc_loop():
    """后台线程：连接 MPV 命名管道，observe eof-reached 实现自动连播。"""
    while True:
        h = _pipe_open(timeout_ms=3000)
        if not h:
            time.sleep(1.5)   # MPV 未启动 / 已退出，稍后重连
            continue
        try:
            # 观察 eof-reached 属性（id=2）：EOF 到达变 true → 自动切下一集
            payload = (json.dumps({"command": ["observe_property", 2,
                                               "eof-reached"]}) + "\n").encode()
            _pipe_write(h, payload)
            while True:
                msg = _pipe_read_message(h)
                if msg is None:
                    break   # 管道断开，重连
                line = msg.decode("utf-8", errors="replace").strip()
                if not line:
                    continue
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                _handle_mpv_event(ev)
        except Exception:
            pass
        finally:
            _pipe_close(h)


_NAV_SIGNAL = _CONFIG_DIR / "bili-nav.signal"   # Lua 写入、Python 轮询的切集信号

def _nav_signal_loop():
    """后台线程：轮询切集信号文件（Lua 的 Ctrl+←/→ 写入），读后删除防重复。"""
    while True:
        try:
            if _NAV_SIGNAL.exists():
                try:
                    nav = _NAV_SIGNAL.read_text(encoding="utf-8").strip()
                    if nav == "next":
                        _switch_episode(+1)
                    elif nav == "prev":
                        _switch_episode(-1)
                finally:
                    try:
                        _NAV_SIGNAL.unlink()
                    except OSError:
                        pass
        except Exception:
            pass
        time.sleep(0.3)


def start_ipc_monitor():
    """启动 MPV IPC 监听线程（幂等）。"""
    global _IPC_THREAD, _SIGNAL_THREAD
    if _IPC_THREAD and _IPC_THREAD.is_alive():
        # IPC 线程活着即认为整套已启动，信号线程一并就绪
        return
    _IPC_THREAD = threading.Thread(target=_mpv_ipc_loop, daemon=True)
    _IPC_THREAD.start()
    if not (_SIGNAL_THREAD and _SIGNAL_THREAD.is_alive()):
        _SIGNAL_THREAD = threading.Thread(target=_nav_signal_loop, daemon=True)
        _SIGNAL_THREAD.start()


# ============================================================================
# 6. 唤起播放器
# ============================================================================

# 会话级跟踪当前 mpv 进程：新播放前清退旧实例，防双开 + IPC 管道冲突
_MPV_PROC = None


def _pid_exe_path(pid: int) -> str:
    """取进程的可执行文件完整路径（取不到返回 ""）。"""
    import ctypes
    from ctypes import wintypes
    if sys.platform != "win32":
        return ""
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    k32 = ctypes.windll.kernel32
    # 64 位下句柄会被截断成 32 位 int → 必须显式声明 restype/argtypes
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        return ""
    try:
        k32.QueryFullProcessImageNameW.restype = wintypes.BOOL
        k32.QueryFullProcessImageNameW.argtypes = [
            wintypes.HANDLE, wintypes.DWORD, ctypes.c_wchar_p,
            ctypes.POINTER(wintypes.DWORD)]
        buf = ctypes.create_unicode_buffer(1024)
        size = wintypes.DWORD(1024)
        if k32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(size)):
            return buf.value
        return ""
    finally:
        ctypes.windll.kernel32.CloseHandle(h)


def _our_mpv_pids() -> list[int]:
    """枚举 mpv.exe，只返回「本软件播放器路径」的那些 PID。

    强杀卡死残留时的安全绳：用户自己单独装的独立 mpv（路径不同）不受牵连，
    避免"我只是用本软件播个视频，结果我另一个窗口里的 mpv 被杀了"。
    """
    if sys.platform != "win32":
        return []
    try:
        player = find_player()
    except Exception:
        return []
    if not player:
        return []
    want = str(Path(player).resolve()).lower()
    try:
        out = _run_silent(["tasklist", "/FI", "IMAGENAME eq mpv.exe",
                           "/FO", "CSV", "/NH"],
                          capture_output=True, text=True, timeout=5)
    except Exception:
        return []
    pids = []
    for line in (out.stdout or "").splitlines():
        parts = [p.strip().strip('"') for p in line.split('","')]
        if len(parts) < 2 or not parts[1].isdigit():
            continue
        pid = int(parts[1])
        if _pid_exe_path(pid).lower() == want:
            pids.append(pid)
    return pids


def _wait_pipe_gone(timeout: float) -> bool:
    """等命名管道消失（旧 mpv 退出后管道自动释放）。"""
    deadline = time.time() + timeout
    while time.time() < deadline:
        h = _pipe_open(timeout_ms=100)
        if not h:
            return True
        _pipe_close(h)
        time.sleep(0.15)
    return False


def _wait_pipe_ready(timeout: float) -> bool:
    """等新 mpv 的命名管道建立起来。"""
    deadline = time.time() + timeout
    while time.time() < deadline:
        h = _pipe_open(timeout_ms=200)
        if h:
            _pipe_close(h)
            return True
        time.sleep(0.2)
    return False


def _quit_previous_mpv(timeout: float = 4.0) -> bool:
    """新播放前清退旧 mpv（含上次应用退出留下的孤儿）。

    三步：IPC quit（优雅，会释放 WASAPI 独占音频设备）→ 等管道释放 →
    仍被占则强杀（卡死的 mpv 不响应 quit，如 GPU 挂起/死等网络流）。

    返回：管道是否已释放。False 意味着新 mpv 拿不到管道，切集/连播/
    鼠标交互会静默失效——调用方必须据此告知用户，而不是无声继续。
    """
    global _MPV_PROC
    # 先摘除 _MPV_PROC 引用：本函数主动清退（含强杀）导致的非 0 退出，
    # 不应被后台输出监控线程误报为"mpv 加载失败退出"。
    proc = _MPV_PROC
    _MPV_PROC = None
    released = True
    # 管道被占 = 有旧 mpv（含孤儿）在运行
    probe = _pipe_open(timeout_ms=200)
    if probe:
        _pipe_close(probe)
        _ipc_send_cmd(["quit"])
        released = False
        deadline = time.time() + timeout
        while time.time() < deadline:
            h = _pipe_open(timeout_ms=100)
            if not h:
                released = True  # 管道已释放，旧 mpv 已退出
                break
            _pipe_close(h)
            time.sleep(0.15)
        if not released:
            for pid in _our_mpv_pids():
                try:
                    _run_silent(["taskkill", "/F", "/PID", str(pid)],
                                capture_output=True, timeout=5)
                except Exception:
                    pass
            released = _wait_pipe_gone(2.0)
    # 跟踪到的进程仍存活 → 强杀兜底
    if proc is not None and proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=1.0)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
        released = _wait_pipe_gone(1.0) or released
    return released


def _pause_browser_media():
    """发送 Windows 媒体暂停键(VK_MEDIA_PLAY_PAUSE),浏览器会响应暂停视频。"""
    if sys.platform != "win32":
        return
    try:
        import ctypes
        VK_MEDIA_PLAY_PAUSE = 0xB3
        KEYEVENTF_EXTENDEDKEY = 0x0001
        KEYEVENTF_KEYUP = 0x0002
        ctypes.windll.user32.keybd_event(VK_MEDIA_PLAY_PAUSE, 0, KEYEVENTF_EXTENDEDKEY, 0)
        ctypes.windll.user32.keybd_event(VK_MEDIA_PLAY_PAUSE, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, 0)
    except Exception:
        pass  # 静默失败,不影响主流程


def _probe_http_port(host: str, log=None, timeout: float = 0.3) -> str | None:
    """探测同 host 上常见 HTTP 代理端口是否能连通。
    返回 http://host:port/ 或 None。
    """
    import socket
    # 常见 HTTP 代理端口（按流行度排序）
    # Clash: 7890, 7891 | v2rayN: 10809, 10808 | 通用: 8080, 8118 | SS: 1080
    ports = [7890, 10809, 8080, 8118, 1080, 7891, 10808]
    for port in ports:
        try:
            with socket.create_connection((host, port), timeout=timeout):
                return f"http://{host}:{port}/"
        except (socket.timeout, ConnectionRefusedError, OSError):
            continue
    return None


def _resolve_proxy_url(emit=None) -> tuple[str | None, str | None]:
    """解析代理 URL: 优先环境变量,其次 Windows 系统代理注册表。

    返回 (mpv_proxy, ytdlp_proxy):
    - mpv_proxy: 给 mpv --http-proxy 用,必须是 http://host:port/ 格式(None = 不代理)
    - ytdlp_proxy: 给 yt-dlp --proxy 用,可以是 socks5:// 或 http://(None = 不代理)

    处理逻辑:
    - http:// 代理 → 两个都返回同一个
    - socks5:// 代理 → 探测同 host 的 HTTP 端口:mpv 用 http://,yt-dlp 用原 socks5://
    - PAC 脚本 → 无法解析,返回 (None, None) 并给提示
    """
    def _log(msg):
        if emit:
            try:
                emit(msg)
            except Exception:
                pass

    raw_proxy = None

    # 1) 进程级环境变量
    for k in ("HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy", "ALL_PROXY", "all_proxy"):
        v = os.environ.get(k)
        if v and v.strip():
            raw_proxy = v.strip()
            _log(f"    [proxy] {k}={raw_proxy}")
            break

    # 2) Windows 系统代理 (注册表)
    if not raw_proxy and sys.platform == "win32":
        try:
            import winreg
            with winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            ) as key:
                enable, _ = winreg.QueryValueEx(key, "ProxyEnable")
                if enable:
                    server, _ = winreg.QueryValueEx(key, "ProxyServer")
                    if server and str(server).strip():
                        raw_proxy = str(server).strip()
                        if "://" not in raw_proxy:
                            raw_proxy = "http://" + raw_proxy
                        _log(f"    [proxy] 系统代理={raw_proxy}")
        except Exception:
            pass

    if not raw_proxy:
        return None, None

    lower = raw_proxy.lower()

    # 3) PAC 自动配置脚本(ProxyServer 是 URL 不是 host:port)
    if ".pac" in lower and ("://" in lower):
        _log(f"    [proxy][!] 检测到 PAC 自动配置脚本,无法解析具体代理地址")
        _log(f"    [proxy][!] 请手动设置 HTTPS_PROXY 环境变量,或在系统代理里改用 host:port")
        return None, None

    # 4) http:// / https:// 代理 → mpv 和 yt-dlp 都直接用
    if lower.startswith(("http://", "https://")):
        return raw_proxy, raw_proxy

    # 5) socks5:// / socks4:// 代理 → 探测同 host 的 HTTP 端口
    if lower.startswith("socks"):
        import urllib.parse as up
        try:
            parsed = up.urlparse(raw_proxy)
            host = parsed.hostname or "127.0.0.1"
        except Exception:
            host = "127.0.0.1"

        _log(f"    [proxy] 检测到 socks 代理: {raw_proxy}")
        _log(f"    [proxy] mpv 不支持 socks,探测 {host} 的 HTTP 端口...")

        http_proxy = _probe_http_port(host, _log)
        if http_proxy:
            _log(f"    [proxy][+] 找到 HTTP 代理: {http_proxy}")
            _log(f"    [proxy]    mpv → {http_proxy} (拉 CDN 流)")
            _log(f"    [proxy]    yt-dlp → {raw_proxy} (解析 URL)")
            return http_proxy, raw_proxy
        else:
            _log(f"    [proxy][!] 未找到 HTTP 代理端口")
            _log(f"    [proxy][!] mpv 将直连(可能无法播放 4K 流)")
            _log(f"    [proxy][!] 建议在代理工具里开启 HTTP 代理端口(如 Clash 默认 7890)")
            return None, raw_proxy

    # 6) 其他格式,原样返回
    return raw_proxy, raw_proxy


# ---- YouTube 限流探测 ------------------------------------------------------
# 2026-10-19 实测（代理出口被 YouTube 标记的会话）：
# android_vr 等默认 client 拿到的播放地址，CDN（gvs）只放行每个 URL 的前
# ~2.5MB——无 Range / 开放 Range / 中段 Range 全部 403，mpv（固定发
# Range: bytes=0-）必然失败，表现为"mpv 窗口一闪即逝"。
# 换 player_client=android 拿到的地址不受此限制（代价：最高 360p muxed）。
# 本函数播放前探测一次（每会话缓存），决定 ytdl_hook 用哪个 client。

_YT_THROTTLED: tuple[bool, float, tuple] | None = None  # (结果, 时间戳, 代理组合)
_YT_THROTTLE_TTL = 30 * 60  # 缓存有效期（秒）


def _probe_url_range(url: str, start: int, end: int, proxy: str,
                     headers: dict = None) -> int:
    """经代理对 url 发一次有界 Range 请求，返回 HTTP 状态码。失败返回 0。"""
    import http.client
    try:
        parsed = urllib.parse.urlparse(url)
        if proxy:
            p = urllib.parse.urlparse(proxy)
            conn = http.client.HTTPSConnection(
                p.hostname, p.port or 80, timeout=15
            )
            conn.set_tunnel(parsed.hostname, parsed.port or 443)
        else:
            # 无代理（直连 / TUN / 全局 VPN）：直接连目标。
            # 原来空代理时 urlparse("").hostname 为 None → TypeError → 返回 0 →
            # 被误判"限流"，整个会话被降到 360p（2026-11-26 审查 P0-2）。
            conn = http.client.HTTPSConnection(
                parsed.hostname, parsed.port or 443, timeout=15
            )
        try:
            hdrs = dict(headers or {})
            hdrs["Range"] = f"bytes={start}-{end}"
            hdrs.setdefault("Accept", "*/*")
            conn.request("GET", parsed.path + ("?" + parsed.query if parsed.query else ""),
                         headers=hdrs)
            resp = conn.getresponse()
            resp.read()
            return resp.status
        finally:
            conn.close()
    except Exception:
        return 0


# ---- 设备硬件自适应探测 & YouTube 主动选流配比 ----------------------------
# 对齐 B 站 pick_dolby_streams() 的选流哲学：不再让 yt-dlp 盲拉 4K 默认流，
# 而是根据当前设备的物理显示分辨率 + 显卡硬解能力（AV1 / VP9 / H.264）动态配比：
#   1. 分辨率上限按屏幕短边分档：4K(>=2000)→2160p / 2K(>=1350)→1440p / 其余→1080p
#   2. 编码权重按显卡硬解能力自适应：
#        AV1 硬解卡  → AV1(3) > VP9(2) > H.264(1)
#        VP9 硬解卡  → VP9(3) > H.264(2) > AV1(0)（自动避开 >=1080p AV1 软解掉帧）
#        老旧显卡    → H.264(3) > VP9(1) > AV1(0)
#   3. 音频流优先级：Opus(2) > AAC/m4a(1) > 其他(0)，同编码取最高码率
#   4. 单次 yt-dlp -J 拿到全量 formats：选流 + 限流 Range 探测合一，省去 mpv
#      ytdl_hook 二次调用 yt-dlp 的 3~8 秒耗时；直播流 / 异常自动回退 ytdl_hook。

_DEVICE_PROFILE: dict | None = None

_VIRTUAL_GPU_KEYWORDS = (
    "virtual", "remote", "basic display", "parsec", "gameviewer",
    "zako", "spacedesk", "citrix", "vmware", "vbox", "mirror",
)


def _safe_float(val, default: float = 0.0) -> float:
    try:
        if val is None:
            return default
        return float(val)
    except (TypeError, ValueError):
        return default


def _safe_int(val, default: int = 0) -> int:
    return int(round(_safe_float(val, float(default))))


def _detect_display_info() -> tuple[int, int, int]:
    """返回主显示器真实物理分辨率与刷新率 (width, height, refresh_hz)，不受 Windows DPI 缩放影响。
    优先取主屏（避免挂了一台闲置 4K 电视却在 1080p 主屏看时误拉 4K）；失败时再枚举其他屏。
    """
    if sys.platform != "win32":
        return (1920, 1080, 60)
    try:
        import ctypes

        class _DEVMODEW(ctypes.Structure):
            _fields_ = [
                ("dmDeviceName", ctypes.c_wchar * 32),
                ("dmSpecVersion", ctypes.c_uint16),
                ("dmDriverVersion", ctypes.c_uint16),
                ("dmSize", ctypes.c_uint16),
                ("dmDriverExtra", ctypes.c_uint16),
                ("dmFields", ctypes.c_uint32),
                ("dmPositionX", ctypes.c_int32),
                ("dmPositionY", ctypes.c_int32),
                ("dmDisplayOrientation", ctypes.c_uint32),
                ("dmDisplayFixedOutput", ctypes.c_uint32),
                ("dmColor", ctypes.c_int16),
                ("dmDuplex", ctypes.c_int16),
                ("dmYResolution", ctypes.c_int16),
                ("dmTTOption", ctypes.c_int16),
                ("dmCollate", ctypes.c_int16),
                ("dmFormName", ctypes.c_wchar * 32),
                ("dmLogPixels", ctypes.c_uint16),
                ("dmBitsPerPel", ctypes.c_uint32),
                ("dmPelsWidth", ctypes.c_uint32),
                ("dmPelsHeight", ctypes.c_uint32),
                ("dmDisplayFlags", ctypes.c_uint32),
                ("dmDisplayFrequency", ctypes.c_uint32),
            ]

        class _DISPLAY_DEVICEW(ctypes.Structure):
            _fields_ = [
                ("cb", ctypes.c_uint32),
                ("DeviceName", ctypes.c_wchar * 32),
                ("DeviceString", ctypes.c_wchar * 128),
                ("StateFlags", ctypes.c_uint32),
                ("DeviceID", ctypes.c_wchar * 128),
                ("DeviceKey", ctypes.c_wchar * 128),
            ]

        u32 = ctypes.windll.user32
        # 1) 优先取主显示器（EnumDisplaySettingsW(None, -1) 即主屏真实物理模式）
        dm = _DEVMODEW()
        dm.dmSize = ctypes.sizeof(_DEVMODEW)
        if u32.EnumDisplaySettingsW(None, -1, ctypes.byref(dm)):
            w, h = int(dm.dmPelsWidth), int(dm.dmPelsHeight)
            hz = int(dm.dmDisplayFrequency) or 60
            if w > 0 and h > 0:
                return (w, h, hz)

        # 2) 回退：枚举所有已挂载显示器
        best: tuple[int, int, int] | None = None
        i = 0
        while i < 16:
            dd = _DISPLAY_DEVICEW()
            dd.cb = ctypes.sizeof(_DISPLAY_DEVICEW)
            if not u32.EnumDisplayDevicesW(None, i, ctypes.byref(dd), 0):
                break
            i += 1
            if not (dd.StateFlags & 1):  # DISPLAY_DEVICE_ATTACHED_TO_DESKTOP
                continue
            dm2 = _DEVMODEW()
            dm2.dmSize = ctypes.sizeof(_DEVMODEW)
            if u32.EnumDisplaySettingsW(dd.DeviceName, -1, ctypes.byref(dm2)):
                w, h = int(dm2.dmPelsWidth), int(dm2.dmPelsHeight)
                hz = int(dm2.dmDisplayFrequency) or 60
                if w > 0 and h > 0:
                    if best is None or min(w, h) > min(best[0], best[1]):
                        best = (w, h, hz)
        if best:
            return best
    except Exception:
        pass
    return (1920, 1080, 60)


def _detect_display_resolution() -> tuple[int, int]:
    w, h, _ = _detect_display_info()
    return (w, h)


def _detect_gpu_names() -> list[str]:
    """从 Windows 注册表显示适配器类读取真实显卡名称（毫秒级，不依赖 wmic）。"""
    if sys.platform != "win32":
        return []
    raw: list[str] = []
    try:
        import winreg
        cls_path = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}"
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, cls_path) as k:
            for i in range(32):
                try:
                    sub = winreg.EnumKey(k, i)
                except OSError:
                    break
                if not sub.isdigit():
                    continue
                try:
                    with winreg.OpenKey(k, sub) as sk:
                        desc, _ = winreg.QueryValueEx(sk, "DriverDesc")
                        if desc and desc not in raw:
                            raw.append(str(desc))
                except OSError:
                    continue
    except Exception:
        return []
    # 只保留物理显卡；若全是虚拟适配器则返回空列表（走统一保守默认 VP9，不误判为老卡）
    return [
        g for g in raw
        if not any(kw in g.lower() for kw in _VIRTUAL_GPU_KEYWORDS)
    ]


def _classify_gpu_hwdec(gpu_names: list[str]) -> tuple[bool, bool]:
    """根据显卡名称列表判断 (av1_hwdec, vp9_hwdec)。双显卡取并集能力。"""
    if not gpu_names:
        return (False, True)  # 无法识别时保守回退：VP9 优先，避免盲目软解高分 AV1

    av1 = False
    vp9 = False
    for name in gpu_names:
        low = name.lower()
        # ── NVIDIA ──
        if "nvidia" in low or "geforce" in low or "quadro" in low or "rtx" in low:
            # Quadro RTX 3000/4000/5000/6000/8000 为 Turing 架构，无 AV1 硬解，必须先排除
            if "quadro rtx" in low:
                vp9 = True
            # RTX 30/40/50 系、RTX A 系、RTX Ada、RTX PRO Blackwell、L4/L40/H100/B100/B200 支持 AV1 硬解
            elif (re.search(r"\brtx\s*[345]\d{3}\b", low)
                  or re.search(r"\brtx\s*a\d{3,4}\b", low)
                  or ("rtx" in low and ("ada" in low or "blackwell" in low))
                  or re.search(r"\brtx\s*pro\s*\d{3,4}\b", low)
                  or re.search(r"\b(l4|l40|h100|h200|b100|b200)\b", low)):
                av1 = True
                vp9 = True
            elif (re.search(r"\b(rtx\s*2\d{3}|gtx\s*(950|960|10\d{2}|16\d{2})|mx\s*[1-5]\d{2})\b", low)
                  or re.search(r"\bquadro\s*[pt]\d+", low)
                  or re.search(r"\bnvidia\s+t(400|600|1000|2000)\b", low)):
                vp9 = True

        # ── AMD ──
        if "amd" in low or "radeon" in low:
            # RX 6600+ / 7000 / 8000 / 9000（含 M/S 移动端后缀）、RDNA2/3/3.5 核显（610M/660M/680M/740M/760M/780M/840M/860M/880M/890M）、PRO W6/W7
            # 排除 Navi 24（RX 6400 / 6500 / 6500M / 6300M 无 AV1 解码器）
            is_navi24 = bool(re.search(r"\brx\s*6[345]00[a-z]?\b", low))
            if (not is_navi24 and (
                    re.search(r"\brx\s*[6789]\d{3}[a-z]?\b", low)
                    or re.search(r"\b(610m|660m|680m|740m|760m|780m|840m|860m|880m|890m)\b", low)
                    or re.search(r"\bpro\s*w[67]\d{3}\b", low))):
                av1 = True
                vp9 = True
            elif (re.search(r"\brx\s*(4\d{2}|5\d{2}|5\d{3}[a-z]?|6[345]00[a-z]?)\b", low)
                  or "vega" in low
                  or "radeon(tm) graphics" in low):
                vp9 = True

        # ── Intel ──
        if "intel" in low:
            # Arc 独显/核显、11 代+ Iris Xe、UHD 710/730/750/770、Core Ultra "Intel(R) Graphics"
            if ("arc" in low
                    or "iris(r) xe" in low
                    or "iris xe" in low
                    or re.search(r"uhd\s*graphics\s*7[1357]0\b", low)
                    or re.search(r"intel\(r\)\s*graphics\b", low)):
                av1 = True
                vp9 = True
            elif (re.search(r"\b(hd\s*graphics\s*[56]\d{2}|uhd\s*graphics)\b", low)
                  or "iris" in low):
                vp9 = True

    return (av1, vp9 or av1)


def detect_device_profile(force_refresh: bool = False) -> dict:
    """探测本机主屏物理分辨率/刷新率与显卡硬解能力，生成 YouTube 选流配比画像（进程内缓存）。"""
    global _DEVICE_PROFILE
    if _DEVICE_PROFILE is not None and not force_refresh:
        return _DEVICE_PROFILE

    w, h, hz = _detect_display_info()
    short_side = min(w, h)
    # 短边 >= 1700（涵盖 2880x1800 2.8K / 3200x1800 / 3840x2160 4K）给 2160p 超采
    if short_side >= 1700:
        max_height, res_tier = 2160, ("4K" if short_side >= 2000 else "2.8K+")
    elif short_side >= 1350:
        max_height, res_tier = 1440, "2K"
    else:
        max_height, res_tier = 1080, "1080p"

    gpus = _detect_gpu_names()
    av1_hwdec, vp9_hwdec = _classify_gpu_hwdec(gpus)
    if av1_hwdec:
        codec_weights = {"av1": 3, "vp9": 2, "avc": 1}
        codec_tier = "全编码硬解(AV1/VP9/H.264 画质优先)"
    elif vp9_hwdec:
        codec_weights = {"vp9": 3, "avc": 2, "av1": 0}
        codec_tier = "VP9 硬解优先(避开高分AV1软解)"
    else:
        codec_weights = {"avc": 3, "vp9": 1, "av1": 0}
        codec_tier = "H.264 兼容优先"

    profile = {
        "width": w,
        "height": h,
        "refresh_hz": hz,
        "max_height": max_height,
        "tier": res_tier,
        "gpus": gpus,
        "av1_hwdec": av1_hwdec,
        "vp9_hwdec": vp9_hwdec,
        "codec_weights": codec_weights,
        "codec_tier": codec_tier,
        "summary": f"{w}x{h}@{hz}Hz({res_tier}) → 上限 {max_height}p | {codec_tier}",
    }
    _DEVICE_PROFILE = profile
    return profile


def _yt_codec_family(vcodec: str | None) -> str:
    vc = (vcodec or "").lower()
    if vc.startswith("av01") or vc == "av1":
        return "av1"
    if vc.startswith("vp09") or vc.startswith("vp9"):
        return "vp9"
    if vc.startswith("avc1") or "h264" in vc or "264" in vc:
        return "avc"
    return "other"


def _yt_audio_weight(acodec: str | None) -> int:
    ac = (acodec or "").lower()
    if "opus" in ac:
        return 2
    if "mp4a" in ac or "aac" in ac:
        return 1
    return 0


def _is_direct_http(fmt: dict) -> bool:
    proto = (fmt.get("protocol") or "").lower()
    if proto:
        return proto in ("https", "http")
    url = (fmt.get("url") or "").lower()
    return url.startswith(("https://", "http://")) and ".m3u8" not in url


def _fmt_short_side(fmt: dict) -> int:
    """按视频短边评估清晰度档位（1080x1920 竖屏短边=1080，与 1920x1080 横屏同等对待）。"""
    w = _safe_int(fmt.get("width"), 0)
    h = _safe_int(fmt.get("height"), 0)
    if w > 0 and h > 0:
        return min(w, h)
    return max(w, h)


def _is_hdr_fmt(fmt: dict) -> bool:
    dr = str(fmt.get("dynamic_range") or "").strip().upper()
    if dr and dr != "SDR":
        return True
    vc = str(fmt.get("vcodec") or "").lower()
    return vc.startswith("vp9.2")


def _is_drc_audio(fmt: dict) -> bool:
    fid = str(fmt.get("format_id") or "").lower()
    note = str(fmt.get("format_note") or "").lower()
    return "-drc" in fid or "drc" in note


def _audio_lang_priority(fmt: dict, video_lang: str) -> int:
    """多语言配音视频选轨优先级：3=原声/默认轨，2=匹配视频主语言，1=无多语言标记，0=其他配音轨。"""
    note = str(fmt.get("format_note") or "").lower()
    if "original" in note or "(default)" in note:
        return 3
    if str(fmt.get("audio_track_type") or "").lower() == "original":
        return 3
    flang = str(fmt.get("language") or "").strip().lower()
    if video_lang and flang:
        vbase = video_lang.split("-")[0]
        fbase = flang.split("-")[0]
        if flang == video_lang or fbase == vbase:
            return 2
    if not flang:
        return 1
    return 0


def _pick_yt_subtitles(info: dict) -> list[str]:
    """从 subtitles / automatic_captions 提取首选中文+英文字幕直链（最多 2 条，vtt/srt 优先）。"""
    subs_map = info.get("subtitles") or {}
    auto_map = info.get("automatic_captions") or {}

    def _find_url(pool: dict, lang_prefs: tuple[str, ...]) -> str | None:
        if not isinstance(pool, dict):
            return None
        for lang in lang_prefs:
            tracks = pool.get(lang)
            if not isinstance(tracks, list):
                continue
            for ext_pref in ("vtt", "srt"):
                for t in tracks:
                    if isinstance(t, dict) and t.get("url") and str(t.get("ext") or "").lower() == ext_pref:
                        return str(t["url"])
        return None

    picked: list[str] = []
    zh_prefs = ("zh-Hans", "zh-CN", "zh", "zh-Hant", "zh-TW")
    en_prefs = ("en", "en-US", "en-GB", "en-orig")
    for prefs in (zh_prefs, en_prefs):
        u = _find_url(subs_map, prefs) or _find_url(auto_map, prefs)
        if u and u not in picked:
            picked.append(u)
    return picked


def build_ytdl_format(profile: dict | None = None) -> str:
    """按设备画像生成动态 --ytdl-format 表达式（用于直播或 ytdl_hook 回退兜底，长边包围盒兼顾横/竖屏）。"""
    p = profile or detect_device_profile()
    mh = p["max_height"]
    max_long = int(round(mh * 16 / 9))
    box = f"[width<={max_long}][height<={max_long}]"
    if p["av1_hwdec"]:
        return (
            f"bestvideo{box}[vcodec^=av01]+bestaudio[acodec^=opus]/"
            f"bestvideo{box}[vcodec^=vp9]+bestaudio[acodec^=opus]/"
            f"bestvideo{box}+bestaudio/best"
        )
    if p["vp9_hwdec"]:
        return (
            f"bestvideo{box}[vcodec^=vp9]+bestaudio[acodec^=opus]/"
            f"bestvideo{box}[vcodec^=avc1]+bestaudio/"
            f"bestvideo{box}[vcodec!^=av01]+bestaudio/best"
        )
    return (
        f"bestvideo{box}[vcodec^=avc1]+bestaudio/"
        f"bestvideo{box}[vcodec!^=av01][vcodec!^=vp9][vcodec!^=vp09]+bestaudio/"
        f"bestvideo{box}[vcodec!^=av01]+bestaudio/best"
    )


def pick_yt_streams(info: dict, profile: dict | None = None) -> dict:
    """对齐 B 站 pick_dolby_streams()：根据设备画像对 YouTube 全量 formats 主动选流配比。

    返回 dict：
      - 直播流或无可用直链：{"fallback_ytdl": True, "reason": ..., "title": ...}
      - 正常点播：{"fallback_ytdl": False, "title": ..., "video_url": ..., "audio_url": ...,
                   "vdesc": ..., "adesc": ..., "http_headers": ..., "video_fmt": ..., "sub_urls": [...]}
    """
    p = profile or detect_device_profile()
    title = str(info.get("title") or "")

    if info.get("is_live") or info.get("live_status") == "is_live":
        return {"fallback_ytdl": True, "reason": "直播流走 ytdl_hook", "title": title}

    raw_fmts = [f for f in (info.get("formats") or []) if isinstance(f, dict)]
    valid = [
        f for f in raw_fmts
        if f.get("url")
        and str(f.get("ext") or "").lower() != "mhtml"
        and "mhtml" not in str(f.get("protocol") or "").lower()
    ]
    vids = [f for f in valid if f.get("vcodec") not in (None, "none")]
    if not vids:
        return {"fallback_ytdl": True, "reason": "未解析到可用视频流", "title": title}

    # 先识别可用独立音轨，避免在无独立音轨时盲选无声纯视频流
    auds = [
        f for f in valid
        if f.get("vcodec") in (None, "none") and f.get("acodec") not in (None, "none")
    ]
    if not auds:
        muxed_vids = [f for f in vids if f.get("acodec") not in (None, "none")]
        if muxed_vids:
            vids = muxed_vids

    max_h = _safe_int(p.get("max_height"), 1080)
    refresh_hz = _safe_int(p.get("refresh_hz"), 60)
    codec_weights = p.get("codec_weights") or {"vp9": 3, "avc": 2, "av1": 0}

    # 1) 分辨率上限筛选：按短边 min(w, h) 比对，兼顾 1080x1920 竖屏视频
    within = [f for f in vids if _fmt_short_side(f) <= max_h]
    if within:
        candidates = within
    else:
        min_s = min(_fmt_short_side(f) for f in vids)
        candidates = [f for f in vids if _fmt_short_side(f) == min_s]

    # 2) 硬解兼容保护：不支持 AV1 硬解的设备自动避开 >=1080p AV1（防软解掉帧）；
    #    不支持 VP9 硬解的老卡优先锁定 H.264（杜绝被 HDR 或高码率 VP9/VP9.2 截胡吃软解）
    if not p.get("av1_hwdec"):
        safe = [
            f for f in candidates
            if not (_yt_codec_family(f.get("vcodec")) == "av1" and _fmt_short_side(f) >= 1080)
        ]
        if safe:
            candidates = safe

    if not p.get("vp9_hwdec"):
        avc_only = [f for f in candidates if _yt_codec_family(f.get("vcodec")) == "avc"]
        if avc_only:
            max_avc_s = max(_fmt_short_side(f) for f in avc_only)
            max_cand_s = max(_fmt_short_side(f) for f in candidates)
            if max_avc_s >= 720 or max_avc_s >= max_cand_s:
                candidates = avc_only

    # 3) 联合降序：短边分辨率 → HDR → 高帧率档(显示器>35Hz时) → 直链协议 → 等效码率/编码决胜
    #    说明：在同分辨率/HDR/帧率下按等效码率（考虑 AV1 1.35x / VP9 1.15x 压缩效率）画质优先决策，
    #    等效码率持平时再按设备编码权重与原始码率决胜。
    _eff_mult = {"av1": 1.35, "vp9": 1.15, "avc": 1.0, "other": 0.9}

    def _video_sort_key(f: dict):
        fam = _yt_codec_family(f.get("vcodec"))
        br = _safe_float(f.get("vbr") or f.get("tbr"), 0.0)
        fps = _safe_float(f.get("fps"), 0.0)
        eff_br = br * _eff_mult.get(fam, 1.0)
        cw = codec_weights.get(fam, 0)
        return (
            _fmt_short_side(f),
            1 if _is_hdr_fmt(f) else 0,
            (1 if fps >= 50 else 0) if refresh_hz > 35 else 0,
            1 if _is_direct_http(f) else 0,
            round(eff_br, 1) if cw > 0 else round(br * 0.5, 1),
            cw,
            br,
        )

    best_v = sorted(candidates, key=_video_sort_key, reverse=True)[0]

    fam = _yt_codec_family(best_v.get("vcodec"))
    fam_label = {"av1": "AV1", "vp9": "VP9", "avc": "H.264"}.get(fam, str(best_v.get("vcodec") or "?"))
    vh = _fmt_short_side(best_v)
    vw_raw, vh_raw = _safe_int(best_v.get("width"), 0), _safe_int(best_v.get("height"), 0)
    is_portrait = (vw_raw > 0 and vh_raw > vw_raw)
    vfps = _safe_int(best_v.get("fps"), 0)
    vbr = _safe_int(best_v.get("vbr") or best_v.get("tbr"), 0)
    hdr_str = " HDR" if _is_hdr_fmt(best_v) else ""
    fps_str = f"{vfps}fps" if vfps > 30 else ""
    br_str = f" {vbr}kbps" if vbr > 0 else ""
    res_str = f"{vw_raw}x{vh_raw}" if is_portrait else f"{vh}p"
    vdesc = f"{fam_label} {res_str}{fps_str}{hdr_str}{br_str} (itag={best_v.get('format_id', '?')})"

    # 4) 音频流配比：非 DRC 优先 → 原声/主语言优先 → 直链协议 → 等效音质(Opus 1.25x / AAC 1.0x，保留 float)
    best_a = None
    if auds:
        non_drc = [f for f in auds if not _is_drc_audio(f)]
        audio_pool = non_drc or auds
        video_lang = str(info.get("language") or "").strip().lower()

        def _audio_sort_key(f: dict):
            aw = _yt_audio_weight(f.get("acodec"))
            abr = _safe_float(f.get("abr") or f.get("tbr"), 0.0)
            eff_abr = abr * (1.25 if aw == 2 else (1.0 if aw == 1 else 0.8))
            return (
                _audio_lang_priority(f, video_lang),
                _safe_float(f.get("language_preference"), 0.0),
                1 if _is_direct_http(f) else 0,
                eff_abr,
                aw,
                abr,
            )

        best_a = sorted(audio_pool, key=_audio_sort_key, reverse=True)[0]
        ac_low = str(best_a.get("acodec") or "").lower()
        ac_label = "Opus" if "opus" in ac_low else ("AAC" if ("mp4a" in ac_low or "aac" in ac_low) else ac_low)
        abr = _safe_int(best_a.get("abr") or best_a.get("tbr"), 0)
        alang = str(best_a.get("language") or "").strip()
        lang_str = f" [{alang}]" if alang else ""
        adesc = (f"{ac_label} {abr}kbps{lang_str}" if abr > 0 else f"{ac_label}{lang_str}")
    elif best_v.get("acodec") not in (None, "none"):
        adesc = f"内置音轨({best_v.get('acodec')})"
    else:
        adesc = "无独立音轨"

    headers = dict(info.get("http_headers") or {})
    headers.update(best_v.get("http_headers") or {})
    sub_urls = _pick_yt_subtitles(info)

    return {
        "fallback_ytdl": False,
        "title": title,
        "video_url": best_v["url"],
        "audio_url": best_a["url"] if best_a else None,
        "vdesc": vdesc,
        "adesc": adesc,
        "http_headers": headers,
        "video_fmt": best_v,
        "sub_urls": sub_urls,
    }


def _run_ytdlp_json(ytdlp_exe: str, page_url: str, ytdlp_proxy: str = "",
                    extra_args: list[str] | None = None, timeout: int = 60) -> tuple[dict | None, str, bool]:
    """单次调用 yt-dlp -J 获取完整视频元信息与 formats 列表，返回 (info, err_msg, is_bot_check)。"""
    cmd = [ytdlp_exe, "--no-warnings", "-J", "--no-playlist", "--socket-timeout", "8"]
    if ytdlp_proxy:
        cmd.append(f"--proxy={ytdlp_proxy}")
    if extra_args:
        cmd.extend(extra_args)
    cmd += ["--", page_url]
    try:
        out = _run_silent(
            cmd, capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=timeout,
        )
    except Exception as e:
        return None, str(e), False
    stderr_full = out.stderr or ""
    is_bot = ("Sign in to confirm" in stderr_full or "not a bot" in stderr_full)
    if out.returncode != 0 or not out.stdout.strip():
        err_lines = [ln.strip() for ln in stderr_full.splitlines() if ln.strip()]
        return None, (err_lines[-1][:200] if err_lines else f"exit={out.returncode}"), is_bot
    try:
        return json.loads(out.stdout), "", False
    except Exception as e:
        return None, f"JSON 解析失败: {e}", False


def resolve_yt_play(page_url: str, log=None) -> dict:
    """YouTube 统一解析入口：设备适配 + 主动选流配比 + 单次解析复用限流探测。

    返回 dict：
      - "ok": False → 缺少 yt-dlp.exe 等不可恢复错误（已打印提示）
      - "ok": True, "direct": True → 选出直链 (video_url/audio_url/sub_urls/title/vdesc/adesc/http_headers/mpv_proxy)
      - "ok": True, "direct": False → 回退 ytdl_hook（透传已解析代理与 skip_throttle_probe，避免重复跑 yt-dlp）
    """
    global _YT_THROTTLED

    def _emit(msg):
        if log:
            try:
                log(msg)
            except Exception:
                pass
        print(msg, flush=True)

    ytdlp_exe = str(_exe_dir / "mpv-portable" / "yt-dlp.exe")
    if not os.path.isfile(ytdlp_exe):
        _emit(f"    [!] 未找到 yt-dlp.exe: {ytdlp_exe}")
        _emit("        请从 https://github.com/yt-dlp/yt-dlp/releases 下载 yt-dlp.exe")
        _emit("        放到 mpv-portable/ 目录下与 BiliYTPlayer.exe 同级")
        return {"ok": False}

    profile = detect_device_profile()
    ytdl_fmt = build_ytdl_format(profile)
    _emit(f"    [*] 设备适配: {profile['summary']}")

    mpv_proxy, ytdlp_proxy = _resolve_proxy_url(_emit)
    if mpv_proxy:
        _emit(f"    [→] mpv 代理: {mpv_proxy}")
    if ytdlp_proxy and ytdlp_proxy != mpv_proxy:
        _emit(f"    [→] yt-dlp 代理: {ytdlp_proxy}")

    def _fallback(title: str = "", throttled: bool = False) -> dict:
        return {
            "ok": True,
            "direct": False,
            "title": title,
            "ytdl_format": ytdl_fmt,
            "mpv_proxy": mpv_proxy,
            "ytdlp_proxy": ytdlp_proxy,
            "skip_throttle_probe": True,
            "force_android": throttled,
        }

    proxy_key = (ytdlp_proxy or "", mpv_proxy or "")
    cached_throttled: bool | None = None
    if _YT_THROTTLED is not None:
        val, ts, k = _YT_THROTTLED
        if k == proxy_key and time.time() - ts < _YT_THROTTLE_TTL:
            cached_throttled = val

    extra = ["--extractor-args", "youtube:player_client=android"] if cached_throttled else None
    if cached_throttled:
        _emit("    [*] 当前代理处于限流缓存期，使用 android client 解析…")
    else:
        _emit("    [*] 正在解析 YouTube 流信息并按设备配比…")

    info, err_msg, is_bot = _run_ytdlp_json(ytdlp_exe, page_url, ytdlp_proxy or "", extra_args=extra)
    if not info:
        if is_bot:
            _emit("    [!] 当前代理节点触发 YouTube 人机验证（建议更换干净代理节点），回退 ytdl_hook")
        elif err_msg:
            _emit(f"    [!] yt-dlp 预解析失败 ({err_msg})，回退 ytdl_hook")
        else:
            _emit("    [!] yt-dlp 预解析失败，回退 ytdl_hook 播放")
        return _fallback(throttled=bool(cached_throttled))

    try:
        picked = pick_yt_streams(info, profile)
    except Exception as e:
        _emit(f"    [!] 选流异常 ({e})，回退 ytdl_hook")
        return _fallback(title=str(info.get("title") or ""), throttled=bool(cached_throttled))

    if picked.get("fallback_ytdl"):
        _emit(f"    [*] {picked.get('reason', '回退 ytdl_hook')}")
        return _fallback(title=picked.get("title") or "", throttled=bool(cached_throttled))

    # 限流探测（复用刚选出来的 video_fmt，不再额外跑一次 yt-dlp！）
    if cached_throttled is None:
        vfmt = picked["video_fmt"]
        size = _safe_int(vfmt.get("filesize") or vfmt.get("filesize_approx"), 0)
        # 小文件（<4MB 或无 filesize）无法代表大文件限流，跳过探测但不缓存"不限流"
        if vfmt.get("url") and size >= 4 * 1024 * 1024:
            mid = size // 2
            status = _probe_url_range(
                vfmt["url"], mid, mid + 1024 * 1024 - 1,
                mpv_proxy or "", picked.get("http_headers"),
            )
            if status != 0:
                # 只有明确的 403 才是 CDN 限流锁片（416 可能是 filesize_approx 估高，不应误判）
                if status == 403:
                    _YT_THROTTLED = (True, time.time(), proxy_key)
                    _emit("    [!] 检测到 YouTube CDN 限流(403)，切换 android client 重新配比…")
                    info2, _, _ = _run_ytdlp_json(
                        ytdlp_exe, page_url, ytdlp_proxy or "",
                        extra_args=["--extractor-args", "youtube:player_client=android"],
                    )
                    if not info2:
                        _emit("    [!] android client 预解析失败，回退 ytdl_hook(android)")
                        return _fallback(title=picked.get("title") or "", throttled=True)
                    try:
                        picked2 = pick_yt_streams(info2, profile)
                    except Exception:
                        return _fallback(title=picked.get("title") or "", throttled=True)
                    if not picked2.get("fallback_ytdl"):
                        picked = picked2
                    else:
                        return _fallback(title=picked2.get("title") or picked.get("title") or "", throttled=True)
                elif 200 <= status < 300:
                    _YT_THROTTLED = (False, time.time(), proxy_key)

    sub_cnt = len(picked.get("sub_urls") or [])
    sub_hint = f" | 字幕×{sub_cnt}" if sub_cnt else ""
    _emit(f"    [+] 选流配比: {picked['vdesc']} | {picked['adesc']}{sub_hint}")
    return {
        "ok": True,
        "direct": True,
        "title": picked["title"],
        "video_url": picked["video_url"],
        "audio_url": picked["audio_url"],
        "vdesc": picked["vdesc"],
        "adesc": picked["adesc"],
        "http_headers": picked["http_headers"],
        "sub_urls": picked.get("sub_urls") or [],
        "mpv_proxy": mpv_proxy,
        "ytdl_format": ytdl_fmt,
    }


def _yt_is_throttled(ytdlp_exe: str, page_url: str, ytdlp_proxy: str,
                     probe_proxy: str = "", log=None) -> bool:
    """解析一次视频，抽中段范围探测 CDN 是否限流。异常/探测失败一律按不限流处理。

    ytdlp_proxy：yt-dlp 解析用的代理；probe_proxy：探测 CDN 用的代理——
    真正拉 CDN 的是 mpv，所以调用方应传 mpv 的 HTTP 代理（socks 场景下
    HTTP CONNECT 探测 socks 端口必然失败，不能再拿 yt-dlp 的代理探测）。
    只有明确的 403 才判限流，2xx 才缓存不限流；探测失败（状态码 0）或其他
    4xx/5xx（如 416）及小文件（<4MB / 缺失 filesize）均不误判、不缓存，
    结果缓存 30 分钟且绑定代理组合，代理变了或过期就重新探测。
    """
    global _YT_THROTTLED
    key = (ytdlp_proxy or "", probe_proxy or "")
    if _YT_THROTTLED is not None:
        val, ts, k = _YT_THROTTLED
        if k == key and time.time() - ts < _YT_THROTTLE_TTL:
            return val

    def _remember(val: bool) -> bool:
        global _YT_THROTTLED
        _YT_THROTTLED = (val, time.time(), key)
        return val

    if log:
        try:
            log("    [*] 正在探测 YouTube 线路…")
        except Exception:
            pass

    try:
        cmd = [ytdlp_exe, "--no-warnings", "-J", "--no-playlist",
               "--format", build_ytdl_format()]
        if ytdlp_proxy:
            cmd.append(f"--proxy={ytdlp_proxy}")
        cmd += ["--", page_url]
        out = _run_silent(cmd, capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=90)
        if out.returncode != 0:
            return False  # 解析失败（网络等）：不下结论，不缓存
        data = json.loads(out.stdout)
        fmts = data.get("requested_formats") or [data]
        f = next((x for x in fmts if x.get("vcodec") != "none"), None) or fmts[0]
        url = f.get("url")
        size = _safe_int(f.get("filesize") or f.get("filesize_approx"), 0)
        if not url or size < 4 * 1024 * 1024:
            return False  # 小文件或缺失 filesize 无法代表大文件限流，不缓存
        mid = size // 2
        status = _probe_url_range(url, mid, mid + 1024 * 1024 - 1,
                                  probe_proxy or "", f.get("http_headers"))
        if status == 403:
            return _remember(True)
        if 200 <= status < 300:
            return _remember(False)
        return False  # 探测失败(0)或其他 4xx/5xx(如 416)：不误判、不缓存
    except Exception:
        return False


def _cleanup_stale_cookie_files():
    """自愈：清掉旧版本 atexit 没删干净的明文 cookie 文件。

    只删 30 秒前的，避免误删同机旧版实例刚写、还在用的文件。
    新链路完全不产生 cookie 文件，这个函数迟早可以拿掉。
    """
    import glob
    import tempfile
    try:
        d = tempfile.gettempdir()
        for p in glob.glob(os.path.join(d, "bili_cookies_*.txt")):
            try:
                if time.time() - os.path.getmtime(p) > 30:
                    os.unlink(p)
            except Exception:
                pass
    except Exception:
        pass


def _drain_mpv_output(proc, tail, start_ts: float, emit,
                      reported_evt: threading.Event):
    """持续排空 mpv 合并输出，并在起播早期异常退出时把错误摘要回传 GUI。

    实测 Windows 编译版 mpv.exe（GUI 子系统）把 [ytdl_hook] ERROR / Failed 等
    报错写到 stdout 而非 stderr，且 ytdl_hook 往往在起播 3~8 秒后才失败退出(code=2)——
    此时 0.3s 秒退检查早已结束，不在此处兜底就会出现"窗口闪退但状态栏还显示正在播放"。
    """
    try:
        for line in proc.stdout:
            s = line.strip()
            if s and not s.startswith(("V:", "AV:", "A:")):
                tail.append(s)
    except Exception:
        pass
    try:
        rc = proc.wait(timeout=2)
    except Exception:
        return
    if (rc and not reported_evt.is_set()
            and _MPV_PROC is proc and (time.time() - start_ts) < 30):
        err_lines = [
            x for x in tail
            if any(k in x for k in ("ERROR", "Error", "Failed", "Cannot open"))
        ]
        # 已正常出画面（VO: 已初始化）且无错误行时，多为外部强关窗口，不误报加载失败
        if not err_lines and any(x.startswith("VO:") for x in tail):
            return
        reported_evt.set()
        code_str = f"0x{rc:08X}" if rc > 255 else str(rc)
        summary = "\n        ".join((err_lines or list(tail))[-3:])
        emit(f"    [!] mpv 加载失败退出 (code={code_str})")
        if summary:
            emit(f"        {summary[:400]}")


def launch_player(player_path, video_url, title, audio_url=None, sessdata=None, log=None,
                  http_headers=None, http_proxy=None, direct=False, ytdl_format=None,
                  sub_urls=None, ytdlp_proxy=None, skip_throttle_probe=False, force_android=False):
    """唤起 mpv 播放。
    - B 站（有 sessdata）：走 CDN 直链 + 鉴权头 + DASH 音视频分离。
    - YouTube 直链（direct=True）：走 Python 侧设备适配选流后的 CDN 直链 + 代理（免二次 yt-dlp）。
    - 回退（其他）：走 ytdl_hook + 动态设备配比 --ytdl-format + 代理。

    log: 可选回调函数，用于把状态/错误信息传给 GUI（避免 print 在 --windowed 模式下被吞）。
    """
    _cleanup_stale_cookie_files()

    def _emit(msg):
        if log:
            try:
                log(msg)
            except Exception:
                pass
        print(msg, flush=True)

    portable_conf = str(_exe_dir / "mpv-portable" / "portable_config")

    # ── 公共参数 ──────────────────────────────────────────────────────────
    cmd = [
        player_path,
        video_url,
        f"--force-media-title={title}",
        f"--config-dir={portable_conf}",
        # MPV IPC：切集通道（命名管道，< / > 切集 + 播完自动下一集）
        f"--input-ipc-server={IPC_PIPE}",
    ]
    # 硬约束 7：发布版完全静默。mpv 的 --log-file 会把完整命令行（含 Cookie 头）
    # 一并写盘，只在开发态（app_log.enabled()）开启；BILIYTPLAYER_LOG=1 可强制开。
    if app_log.enabled():
        cmd.append("--log-file=" + str(_CONFIG_DIR / "mpv.log"))

    # 注入切集快捷键转发脚本（Lua，绑定 Ctrl+←/Ctrl+→ → 写信号文件）
    lua_script = str(_exe_dir / "bili-ipc.lua")
    if os.path.isfile(lua_script):
        cmd += [f"--script={lua_script}"]

    # ── B 站：CDN 直链 + 鉴权头 + DASH 音视频分离 ──────────────────────────
    # 2026-11-09 修（明文凭证残留）：原先把 SESSDATA 写进 %TEMP% 的
    # Netscape cookie 文件再交给 --cookies-file，清理却挂在 atexit 上——
    # 强杀/崩溃/连续起播都会在盘上留下明文登录态。
    # 改为把 Cookie 直接并进 --http-header-fields（与 Referer 一起），全程不落盘。
    # SESSDATA 是 URL 编码的（逗号为 %2C），不会破坏 mpv 按逗号切分头部。
    if sessdata:
        cmd += [
            "--http-header-fields=Referer: " + REFERER + ",Cookie: SESSDATA=" + sessdata,
            "--user-agent=" + UA,
        ]
        if audio_url:
            # 仅挂外部音频文件；m4s 网络流由 mpv 自动探测，
            # 不强制 --audio-demuxer / --load-scripts（会干扰音轨加载与 Lua 脚本）
            cmd += [
                f"--audio-file={audio_url}",
            ]

    # ── YouTube 直链模式：Python 侧已完成设备适配与选流配比 ─────────────────
    elif direct:
        if http_proxy:
            cmd += [f"--http-proxy={http_proxy}"]
        if http_headers:
            ua_val = None
            extra_hdrs = []
            for k, v in http_headers.items():
                if not k or v is None:
                    continue
                kl = str(k).strip().lower()
                sv = str(v).replace("\r", "").replace("\n", "")
                if kl == "user-agent":
                    ua_val = sv
                elif kl not in ("host", "range", "content-length", "accept-encoding") and "," not in sv:
                    extra_hdrs.append(f"{k}: {sv}")
            if ua_val:
                cmd.append(f"--user-agent={ua_val}")
            if extra_hdrs:
                cmd.append("--http-header-fields=" + ",".join(extra_hdrs))
        if audio_url:
            cmd.append(f"--audio-file={audio_url}")
        for su in (sub_urls or []):
            if su:
                cmd.append(f"--sub-file={su}")

    # ── YouTube 回退：ytdl_hook 解析 + 动态设备配比 + 走系统代理 ────────────
    else:
        ytdlp_exe = str(_exe_dir / "mpv-portable" / "yt-dlp.exe")
        if not os.path.isfile(ytdlp_exe):
            _emit(f"    [!] 未找到 yt-dlp.exe: {ytdlp_exe}")
            _emit(f"        请从 https://github.com/yt-dlp/yt-dlp/releases 下载 yt-dlp.exe")
            _emit(f"        放到 mpv-portable/ 目录下与 BiliYTPlayer.exe 同级")
            return
        # 若上层 resolve_yt_play 已解析过代理，直接复用，不再重复探测
        if skip_throttle_probe:
            mpv_p, ytdlp_p = http_proxy, ytdlp_proxy
        else:
            mpv_p, ytdlp_p = _resolve_proxy_url(_emit)
            if mpv_p:
                _emit(f"    [→] mpv 代理: {mpv_p}")
            if ytdlp_p and ytdlp_p != mpv_p:
                _emit(f"    [→] yt-dlp 代理: {ytdlp_p}")
        ytdl_opts = "socket-timeout=8"
        if ytdlp_p:
            ytdl_opts += f",proxy={ytdlp_p}"
        if mpv_p:
            cmd += [f"--http-proxy={mpv_p}"]
        # 限流会话探测：若上层已判定/已跳过则不再重复跑 yt-dlp -J
        is_yt = ("youtube.com" in video_url or "youtu.be" in video_url)
        use_android = bool(force_android)
        if not skip_throttle_probe and is_yt and _yt_is_throttled(
            ytdlp_exe, video_url, ytdlp_p or "", mpv_p or "", _emit
        ):
            use_android = True
            _emit("    [!] 检测到 YouTube 限流，切换 android client（最高 360p）")
        if use_android:
            ytdl_opts += ",extractor-args=youtube:player_client=android"
        fmt_expr = ytdl_format or build_ytdl_format()
        cmd += [
            f"--script-opts=ytdl_hook-ytdl_path={ytdlp_exe}",
            f"--ytdl-format={fmt_expr}",
            f"--ytdl-raw-options={ytdl_opts}",
        ]

    _emit(f"    唤起 mpv: {title}")
    # 先清退旧 mpv（双开会抢 IPC 管道导致切集/连播失效，且双窗口混播）
    # B-4（2026-10-30）：接管清理结果。清不干净时新 mpv 拿不到 IPC 管道，
    # 画面照常播放但切集/连播/鼠标交互全部失效——这种"看着正常其实残废"
    # 的状态最坑人，必须让调用方知道，好提示用户。
    cleaned = _quit_previous_mpv()
    if not cleaned:
        _emit(f"    [!] 上一个 mpv 没能清退，{IPC_PIPE} 仍被占用")
    # 先发媒体暂停键让浏览器视频暂停,再启动 mpv(避免 mpv 也收到暂停)
    _pause_browser_media()
    time.sleep(0.2)
    # 启动 mpv: 只需抑制控制台弹窗(CREATE_NO_WINDOW), 不能用 SW_HIDE(会隐藏 mpv 主窗口!)
    popen_kw = {}
    if sys.platform == "win32":
        popen_kw["creationflags"] = subprocess.CREATE_NO_WINDOW
    start_ts = time.time()
    reported_evt = threading.Event()
    proc = subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        encoding="utf-8", errors="replace", **popen_kw,
    )
    global _MPV_PROC
    _MPV_PROC = proc
    # 合并排空 stdout+stderr：防管道缓冲写满阻塞 mpv，同时捕获 ytdl_hook 延迟报错。
    output_tail: deque = deque(maxlen=50)
    drain = threading.Thread(
        target=_drain_mpv_output,
        args=(proc, output_tail, start_ts, _emit, reported_evt),
        daemon=True,
    )
    drain.start()

    # 启动 IPC 监听线程：支持 < / > 切集 + 播完自动下一集（幂等）
    start_ipc_monitor()

    # 鉴权信息随 HTTP 头直传，无临时文件需要清理

    # 快速检查 mpv 是否秒退
    time.sleep(0.3)
    code = proc.poll()
    if code is not None and code != 0:
        reported_evt.set()
        drain.join(timeout=0.5)  # 进程已退出，等读线程收完尾
        err = "\n        ".join(list(output_tail)[-3:])
        _emit(f"    [!] mpv 异常退出 (code={code})。")
        if err:
            _emit(f"        {err[:400]}")
    elif code is None:
        # B-4（2026-10-30）：必须确认 IPC 管道真的建立，不能只看进程活着。
        # 管道没建立时画面照播，但切集/连播/鼠标交互全废，用户毫无察觉。
        if _wait_pipe_ready(4.0):
            _emit(f"    [+] mpv 正在播放: {title}")
        else:
            _emit(f"    [!] mpv 已启动，但 {IPC_PIPE} 没能建立")
            _emit("        → 切集(Ctrl+←/→)、自动连播、鼠标交互会失效")
            _emit("        → 通常是残留 mpv 占着同名管道，关掉它再复制一次链接即可")
