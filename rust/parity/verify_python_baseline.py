#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
Offline Python baseline parity verifier for BiliYTPlayer (Stage 0A / T02).

Strictly isolated:
  - Sets sys.dont_write_bytecode = True before importing legacy/ modules.
  - Redirects APPDATA to a TemporaryDirectory before importing legacy/ modules.
  - Stubs missing third-party packages (dotenv, pyperclip, qrcode) in sys.modules
    so legacy/bili_clipboard_dolby.py never invokes pip install.
"""

from __future__ import annotations

import atexit
import importlib.machinery
import importlib.util
import io
import json
import os
import queue
import socket
import sys
import tempfile
import threading
import types
import urllib.parse
from collections import deque
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

# ── 1. Strict isolation BEFORE importing legacy/ ─────────────────────────────
sys.dont_write_bytecode = True

_TMP_APPDATA = tempfile.TemporaryDirectory(prefix="biliyt_baseline_")
atexit.register(_TMP_APPDATA.cleanup)
os.environ["APPDATA"] = _TMP_APPDATA.name


def _install_stubs() -> None:
    if "dotenv" not in sys.modules:
        try:
            __import__("dotenv")
        except ImportError:
            m = types.ModuleType("dotenv")
            m.load_dotenv = lambda *a, **kw: None
            sys.modules["dotenv"] = m

    if "pyperclip" not in sys.modules:
        try:
            __import__("pyperclip")
        except ImportError:
            m = types.ModuleType("pyperclip")
            m.paste = lambda: ""
            m.copy = lambda _t: None
            sys.modules["pyperclip"] = m

    if "qrcode" not in sys.modules:
        try:
            __import__("qrcode")
        except ImportError:
            m = types.ModuleType("qrcode")

            class _StubQRCode:
                def __init__(self, *args, **kwargs):
                    self.modules = [[True, False], [False, True]]

                def add_data(self, _data):
                    pass

                def make(self, fit=True):
                    pass

                def print_ascii(self, invert=True):
                    pass

            m.QRCode = _StubQRCode
            sys.modules["qrcode"] = m

    if "requests" not in sys.modules:
        try:
            __import__("requests")
        except ImportError:
            m = types.ModuleType("requests")

            class _StubSession:
                pass

            m.Session = _StubSession
            sys.modules["requests"] = m


_install_stubs()

REPO_ROOT = Path(__file__).resolve().parents[2]
LEGACY_DIR = REPO_ROOT / "legacy"
FIXTURES_DIR = REPO_ROOT / "rust" / "fixtures"

sys.path.insert(0, str(LEGACY_DIR))

import app_log  # noqa: E402
import bili_clipboard_dolby as bcd  # noqa: E402
import version  # noqa: E402


def _load_pyw(name: str, path: Path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


byp = _load_pyw("bili_yt_player", LEGACY_DIR / "bili_yt_player.pyw")


# ── 2. Test runner helpers ───────────────────────────────────────────────────

class _FakeResponse:
    def __init__(self, payload):
        self._payload = payload

    def raise_for_status(self):
        pass

    def json(self):
        return self._payload


class _FakeSession:
    def __init__(self, responder):
        self._responder = responder

    def get(self, url, params=None, headers=None, timeout=None):
        return _FakeResponse(self._responder(url, params or {}))


class Runner:
    def __init__(self):
        self.passed = 0
        self.failed = 0
        self.cat_stats: dict[str, list[int]] = {}

    def check(self, category: str, name: str, cond: bool, detail: str = "") -> None:
        stats = self.cat_stats.setdefault(category, [0, 0])
        if cond:
            self.passed += 1
            stats[0] += 1
        else:
            self.failed += 1
            stats[1] += 1
            print(f"[FAIL] [{category}] {name}: {detail}")

    def check_eq(self, category: str, name: str, actual, expected) -> None:
        self.check(
            category,
            name,
            actual == expected,
            f"expected={expected!r}, actual={actual!r}",
        )


def _load_json(rel: str) -> dict:
    return json.loads((FIXTURES_DIR / rel).read_text(encoding="utf-8"))


# ── 3. Category verifiers ────────────────────────────────────────────────────

def verify_bili_nav(r: Runner) -> None:
    cat = "bili/nav"
    doc = _load_json("bili/nav.json")
    for case in doc["cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        with patch.object(bcd, "_fast_bili_api", return_value=inp["response"]):
            if exp["ok"]:
                sess, img_k, sub_k = bcd.init_bili_session(inp["sessdata"])
                r.check_eq(cat, f"{name}:keys_and_cookie", (img_k, sub_k, sess._cookies.get("SESSDATA")), (exp["img_key"], exp["sub_key"], inp["sessdata"]))
            else:
                try:
                    bcd.init_bili_session(inp["sessdata"])
                    r.check(cat, name, False, "expected exception, succeeded")
                except Exception as e:
                    r.check(
                        cat,
                        name,
                        type(e).__name__ == exp["error_type"] and exp["error_contains"] in str(e),
                        f"got {type(e).__name__}: {e}",
                    )


def verify_bili_view(r: Runner) -> None:
    cat = "bili/view"
    doc = _load_json("bili/view.json")
    for case in doc["cid_title_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            cid, title = bcd.get_cid_and_title(sess, inp["bvid"], p=inp["p"])
            r.check_eq(cat, f"cid_title/{name}", (cid, title), (exp["cid"], exp["title"]))
        else:
            try:
                bcd.get_cid_and_title(sess, inp["bvid"], p=inp["p"])
                r.check(cat, f"cid_title/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"cid_title/{name}", exp["error_contains"] in str(e), f"err={e}")

    for case in doc["episode_list_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            eps = bcd.fetch_episode_list(sess, "bili", inp["bvid"])
            r.check_eq(cat, f"ep_list/{name}", eps, exp["episodes"])
        else:
            try:
                bcd.fetch_episode_list(sess, "bili", inp["bvid"])
                r.check(cat, f"ep_list/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"ep_list/{name}", exp["error_contains"] in str(e), f"err={e}")


def verify_bili_season(r: Runner) -> None:
    cat = "bili/season"
    doc = _load_json("bili/season.json")
    for case in doc["resolve_ep_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.resolve_episode(sess, inp["ep_id"])
            r.check_eq(cat, f"ep/{name}", got, (exp["bvid"], exp["cid"], exp["title"]))
        else:
            try:
                bcd.resolve_episode(sess, inp["ep_id"])
                r.check(cat, f"ep/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"ep/{name}", exp["error_contains"] in str(e), f"err={e}")

    for case in doc["resolve_ss_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.resolve_ss(sess, inp["ss_id"])
            r.check_eq(cat, f"ss/{name}", got, (exp["bvid"], exp["cid"], exp["title"]))
        else:
            try:
                bcd.resolve_ss(sess, inp["ss_id"])
                r.check(cat, f"ss/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"ss/{name}", exp["error_contains"] in str(e), f"err={e}")

    for case in doc["episode_list_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.fetch_episode_list(sess, inp["source_type"], inp["source_id"])
            r.check_eq(cat, f"ep_list/{name}", got, exp["episodes"])
        else:
            try:
                bcd.fetch_episode_list(sess, inp["source_type"], inp["source_id"])
                r.check(cat, f"ep_list/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"ep_list/{name}", exp["error_contains"] in str(e), f"err={e}")


def verify_bili_media(r: Runner) -> None:
    cat = "bili/media"
    doc = _load_json("bili/media.json")
    for case in doc["cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.resolve_md(sess, inp["md_id"])
            r.check_eq(cat, name, got, (exp["bvid"], exp["cid"], exp["title"]))
        else:
            try:
                bcd.resolve_md(sess, inp["md_id"])
                r.check(cat, name, False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, name, exp["error_contains"] in str(e), f"err={e}")


def verify_bili_playurl(r: Runner) -> None:
    cat = "bili/playurl"
    doc = _load_json("bili/playurl.json")
    for case in doc["validate_playurl_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.get_playurl(
                sess,
                inp["bvid"],
                inp["cid"],
                "7cd084941338484aae1ad9425b84077c",
                "4932caff0ff746eab6f01bf08b70ac45",
            )
            r.check_eq(cat, f"playurl/{name}", got, inp["response"]["data"])
        else:
            try:
                bcd.get_playurl(
                    sess,
                    inp["bvid"],
                    inp["cid"],
                    "7cd084941338484aae1ad9425b84077c",
                    "4932caff0ff746eab6f01bf08b70ac45",
                )
                r.check(cat, f"playurl/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"playurl/{name}", exp["error_contains"] in str(e), f"err={e}")

    for case in doc["validate_pgc_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sess = _FakeSession(lambda _u, _p, resp=inp["response"]: resp)
        if exp["ok"]:
            got = bcd.get_playurl_pgc(sess, inp["bvid"], inp["cid"])
            r.check_eq(cat, f"pgc/{name}", got, inp["response"]["result"])
        else:
            try:
                bcd.get_playurl_pgc(sess, inp["bvid"], inp["cid"])
                r.check(cat, f"pgc/{name}", False, "expected error, succeeded")
            except Exception as e:
                r.check(cat, f"pgc/{name}", exp["error_contains"] in str(e), f"err={e}")

    for case in doc["pick_from_result_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        with redirect_stdout(io.StringIO()):
            if exp["ok"]:
                vurl, aurl, vdesc, adesc = bcd.pick_streams_from_result(inp)
                r.check_eq(
                    cat,
                    f"pick_result/{name}",
                    (vurl, aurl, vdesc, adesc),
                    (exp["video_url"], exp["audio_url"], exp["vdesc"], exp["adesc"]),
                )
            else:
                try:
                    bcd.pick_streams_from_result(inp)
                    r.check(cat, f"pick_result/{name}", False, "expected error, succeeded")
                except Exception as e:
                    r.check(cat, f"pick_result/{name}", exp["error_contains"] in str(e), f"err={e}")


def verify_bili_dash_pick(r: Runner) -> None:
    cat = "bili/dash_pick"
    doc = _load_json("bili/dash_pick.json")
    for case in doc["cases"]:
        name = case["name"]
        exp = case["expected"]
        with redirect_stdout(io.StringIO()):
            vurl, aurl, vdesc, adesc = bcd.pick_dolby_streams(case["input"])
        r.check_eq(
            cat,
            name,
            (vurl, aurl, vdesc, adesc),
            (exp["video_url"], exp["audio_url"], exp["vdesc"], exp["adesc"]),
        )


def verify_common_wbi(r: Runner) -> None:
    cat = "common/wbi"
    doc = _load_json("common/wbi.json")
    for case in doc["mixin_cases"]:
        got = bcd._mixin_key(case["input"]["orig"])
        r.check_eq(cat, f"mixin/{case['name']}", got, case["expected"])

    for case in doc["sign_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        params = dict(inp["params"])
        with patch.object(bcd.time, "time", return_value=inp["wts"]):
            signed = bcd.enc_wbi(params, inp["img_key"], inp["sub_key"])
        got_pairs = [[k, v] for k, v in signed.items()]
        got_qs = urllib.parse.urlencode(signed)
        r.check_eq(cat, f"sign/{name}/pairs", got_pairs, exp["signed_params"])
        r.check_eq(cat, f"sign/{name}/qs", got_qs, exp["query_string"])
        r.check_eq(cat, f"sign/{name}/w_rid", signed.get("w_rid"), exp["w_rid"])


def _make_dummy_app():
    app = byp.App.__new__(byp.App)
    app.recent_ids = deque(maxlen=20)
    app.task_queue = queue.Queue()
    app._log = lambda _msg: None
    return app


def verify_common_link(r: Runner) -> None:
    cat = "common/link"
    doc = _load_json("common/link.json")
    app = _make_dummy_app()
    for case in doc["match_cases"]:
        name = case["name"]
        exp = case["expected"]
        matched = app._match_link(case["input"]["text"])
        if not exp["matched"]:
            r.check_eq(cat, f"match/{name}", matched, None)
        else:
            r.check(cat, f"match/{name}/nonnull", matched is not None, "got None")
            if matched is not None:
                t, raw_id, page = matched
                dedup = f"bili:{raw_id}_p{page}" if t == "bili" else f"{t}:{raw_id}"
                r.check_eq(
                    cat,
                    f"match/{name}/fields",
                    (t, raw_id, page, dedup),
                    (exp["type"], exp["id"], exp["page"], exp["dedup_key"]),
                )

    for seq in doc["enqueue_sequences"]:
        sname = seq["name"]
        seq_app = _make_dummy_app()
        for idx, step in enumerate(seq["steps"]):
            if step["action"] == "refresh":
                seq_app.refresh_monitor()
                continue
            enqueued = seq_app._enqueue_text(step["text"])
            r.check_eq(cat, f"seq/{sname}#{idx}/enqueued", enqueued, step["expected_enqueued"])
            if enqueued:
                task = seq_app.task_queue.get_nowait()
                r.check_eq(cat, f"seq/{sname}#{idx}/task", list(task), step["expected_task"])
            else:
                r.check(cat, f"seq/{sname}#{idx}/queue_empty", seq_app.task_queue.empty(), "unexpected queued item")


def verify_common_protocol(r: Runner) -> None:
    cat = "common/protocol"
    doc = _load_json("common/protocol.json")
    for case in doc["cases"]:
        name = case["name"]
        exp = case["expected"]
        if exp["python_raises"]:
            try:
                byp._parse_protocol_url(case["input"]["argv"])
                r.check(cat, name, False, f"expected {exp['python_raises']}, succeeded")
            except Exception as e:
                r.check_eq(cat, name, type(e).__name__, exp["python_raises"])
        else:
            saw, url = byp._parse_protocol_url(case["input"]["argv"])
            r.check_eq(cat, name, (saw, url), (exp["saw_proto"], exp["url"]))


def _make_fake_winreg(enabled: int, proxy_server: str | None):
    m = types.ModuleType("winreg")
    m.HKEY_CURRENT_USER = 0x80000001

    class _FakeKey:
        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    def OpenKey(_root, _subkey):
        return _FakeKey()

    def QueryValueEx(_key, name):
        if name == "ProxyEnable":
            return (enabled, 4)
        if name == "ProxyServer":
            if proxy_server is None:
                raise FileNotFoundError("ProxyServer")
            return (proxy_server, 1)
        raise FileNotFoundError(name)

    m.OpenKey = OpenKey
    m.QueryValueEx = QueryValueEx
    return m


def verify_common_proxy(r: Runner) -> None:
    cat = "common/proxy"
    doc = _load_json("common/proxy.json")
    env_keys = ("HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy", "ALL_PROXY", "all_proxy")

    for case in doc["resolve_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        probed_hosts: list[str] = []

        def fake_probe(host, _log=None, timeout=0.3):
            probed_hosts.append(host)
            return inp["probe_http_result"]

        saved_env = {k: os.environ.pop(k, None) for k in env_keys}
        try:
            for k, v in inp["env"].items():
                os.environ[k] = v

            winreg_cfg = inp["winreg"]
            if winreg_cfg is not None:
                fake_wr = _make_fake_winreg(winreg_cfg["enabled"], winreg_cfg["proxy_server"])
                with patch.object(bcd.sys, "platform", "win32"), \
                     patch.dict(sys.modules, {"winreg": fake_wr}), \
                     patch.object(bcd, "_probe_http_port", side_effect=fake_probe):
                    got = bcd._resolve_proxy_url()
            else:
                with patch.object(bcd.sys, "platform", "linux"), \
                     patch.object(bcd, "_probe_http_port", side_effect=fake_probe):
                    got = bcd._resolve_proxy_url()
        finally:
            for k in env_keys:
                os.environ.pop(k, None)
            for k, v in saved_env.items():
                if v is not None:
                    os.environ[k] = v

        r.check_eq(cat, f"resolve/{name}/pair", got, (exp["mpv_proxy"], exp["ytdlp_proxy"]))
        r.check_eq(
            cat,
            f"resolve/{name}/probed_host",
            probed_hosts[0] if probed_hosts else None,
            exp["probed_host"],
        )

    for case in doc["probe_port_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        checked_ports: list[int] = []
        open_set = set(inp["open_ports"])

        class _DummySock:
            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        def fake_create_conn(addr, timeout=None):
            _host, port = addr
            checked_ports.append(port)
            if port in open_set:
                return _DummySock()
            raise ConnectionRefusedError(f"port {port} closed")

        with patch.object(socket, "create_connection", side_effect=fake_create_conn):
            got = bcd._probe_http_port(inp["host"])
        r.check_eq(cat, f"probe/{name}/result", got, exp["result"])
        r.check_eq(cat, f"probe/{name}/ports", checked_ports, exp["checked_ports_until_hit"])


def verify_common_qr(r: Runner) -> None:
    cat = "common/qr"
    doc = _load_json("common/qr.json")
    for case in doc["cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]

        if bcd.ENV_PATH.exists():
            bcd.ENV_PATH.unlink()

        poll_iter = iter(inp["polls"])
        poll_calls: list[dict] = []
        statuses: list[str] = []
        cancel_evt = threading.Event()

        def fake_https(host, path, cookie="", extra_headers=None, timeout=10, retries=1):
            if path == "/x/passport-login/web/qrcode/generate":
                g = inp["generate"]
                if g["raise_error"]:
                    raise RuntimeError(g["raise_error"])
                return g["headers"], g["body"].encode("utf-8")
            poll_calls.append({"path": path, "cookie": cookie})
            p = next(poll_iter)
            if inp["cancel_after_polls"] is not None and len(poll_calls) >= inp["cancel_after_polls"]:
                cancel_evt.set()
            if p["raise_error"]:
                raise RuntimeError(p["raise_error"])
            return p["headers"], p["body"].encode("utf-8")

        with redirect_stdout(io.StringIO()), \
             patch.object(bcd, "_fast_https_request", side_effect=fake_https), \
             patch.object(bcd.time, "sleep", return_value=None):
            got = bcd.qr_login_sessdata(
                emit=lambda _m: None,
                draw_qr=lambda _mat: None,
                on_status=lambda s: statuses.append(s),
                cancel=cancel_evt,
                timeout=30,
            )

        r.check_eq(cat, f"{name}/sessdata", got, exp["sessdata"])
        r.check_eq(cat, f"{name}/poll_requests", poll_calls, exp["poll_requests"])
        for s in exp["statuses_contain"]:
            r.check(cat, f"{name}/status:{s}", s in statuses, f"statuses={statuses!r}")
        if exp["saved_env_contains"] is None:
            r.check(cat, f"{name}/no_env_written", not bcd.ENV_PATH.exists(), ".env unexpectedly created")
        else:
            content = bcd.ENV_PATH.read_text(encoding="utf-8") if bcd.ENV_PATH.exists() else ""
            r.check(cat, f"{name}/env_content", exp["saved_env_contains"] in content, f"env={content!r}")


def _reset_episode_state() -> None:
    with bcd._STATE_LOCK:
        bcd._EPISODE_STATE["episodes"] = []
        bcd._EPISODE_STATE["index"] = -1
        bcd._EPISODE_STATE["ctx"] = None
        bcd._EPISODE_STATE["gen"] = 0


def _snapshot_episode_state() -> dict:
    with bcd._STATE_LOCK:
        ctx = bcd._EPISODE_STATE["ctx"]
        return {
            "ep_count": len(bcd._EPISODE_STATE["episodes"]),
            "index": bcd._EPISODE_STATE["index"],
            "has_ctx": ctx is not None,
            "ctx_sessdata": ctx.get("sessdata") if isinstance(ctx, dict) else None,
            "gen": bcd._EPISODE_STATE["gen"],
        }


def verify_common_episode(r: Runner) -> None:
    cat = "common/episode"
    doc = _load_json("common/episode.json")

    for case in doc["sequence_cases"]:
        name = case["name"]
        _reset_episode_state()
        ipc_calls: list[list[str]] = []

        for sidx, step in enumerate(case["steps"]):
            op = step["op"]
            if op == "set":
                ctx = None
                if step["ctx"] is not None:
                    ctx = {
                        "session": object(),
                        "img_key": "img",
                        "sub_key": "sub",
                        "sessdata": step["ctx"]["sessdata"],
                        "pgc": step["ctx"].get("pgc", False),
                    }
                bcd.set_episode_state(step["episodes"], step["index"], ctx)
            elif op == "clear":
                bcd.clear_episode_state()
            elif op == "update_ctx":
                bcd.update_episode_ctx(step["fields"])
            elif op == "switch_while_locked":
                acquired = bcd._SWITCH_LOCK.acquire(blocking=False)
                r.check(cat, f"{name}#{sidx}/acquire_lock", acquired, "lock unexpectedly busy")
                try:
                    with redirect_stdout(io.StringIO()):
                        bcd._switch_episode(step["direction"])
                finally:
                    if acquired:
                        bcd._SWITCH_LOCK.release()
            elif op in ("switch", "mpv_event"):
                mock_play = step.get("mock_play")
                clear_fetch = step.get("clear_during_fetch", False)
                clear_sleep = step.get("clear_during_audio_sleep", False)
                ipc_fail = step.get("ipc_loadfile_fail", False)
                expect_pgc = step.get("expect_pgc_api", False)
                called_api = {"normal": 0, "pgc": 0}

                def fake_get_playurl(*_a, **_kw):
                    called_api["normal"] += 1
                    if clear_fetch:
                        bcd.clear_episode_state()
                    return {"mock": mock_play}

                def fake_get_playurl_pgc(*_a, **_kw):
                    called_api["pgc"] += 1
                    if clear_fetch:
                        bcd.clear_episode_state()
                    return {"mock": mock_play}

                def fake_pick_from_result(_res):
                    return (
                        mock_play["video_url"],
                        mock_play["audio_url"],
                        mock_play["vdesc"],
                        mock_play["adesc"],
                    )

                def fake_ipc_send(cmd):
                    ipc_calls.append(cmd)
                    if ipc_fail and cmd and cmd[0] == "loadfile":
                        return False
                    return True

                def fake_sleep(_secs):
                    if clear_sleep:
                        bcd.clear_episode_state()

                with redirect_stdout(io.StringIO()), \
                     patch.object(bcd, "get_playurl", side_effect=fake_get_playurl), \
                     patch.object(bcd, "get_playurl_pgc", side_effect=fake_get_playurl_pgc), \
                     patch.object(bcd, "pick_streams_from_result", side_effect=fake_pick_from_result), \
                     patch.object(bcd, "_ipc_send_cmd", side_effect=fake_ipc_send), \
                     patch.object(bcd.time, "sleep", side_effect=fake_sleep):
                    if op == "switch":
                        bcd._switch_episode(step["direction"])
                    else:
                        bcd._handle_mpv_event(step["event"])

                if expect_pgc:
                    r.check_eq(cat, f"{name}#{sidx}/pgc_api_used", (called_api["pgc"], called_api["normal"]), (1, 0))
            elif op == "assert_state":
                r.check_eq(cat, f"{name}#{sidx}/state", _snapshot_episode_state(), step["expected"])
            elif op == "assert_ipc_calls":
                r.check_eq(cat, f"{name}#{sidx}/ipc_calls", ipc_calls, step["expected"])

    for case in doc["ipc_loadfile_cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        sent: list[list[str]] = []

        def fake_send(cmd):
            sent.append(cmd)
            if not inp["loadfile_ok"] and cmd and cmd[0] == "loadfile":
                return False
            return True

        with patch.object(bcd, "_ipc_send_cmd", side_effect=fake_send), \
             patch.object(bcd.time, "sleep", return_value=None):
            res = bcd._ipc_loadfile(inp["video_url"], inp["audio_url"], inp["title"])
        r.check_eq(cat, f"ipc_loadfile/{name}/res", res, exp["result"])
        r.check_eq(cat, f"ipc_loadfile/{name}/cmds", sent, exp["commands"])

    _reset_episode_state()


def verify_common_launch_bili(r: Runner) -> None:
    cat = "common/launch_bili"
    doc = _load_json("common/launch_bili.json")
    orig_isfile = bcd.os.path.isfile
    orig_env_log = os.environ.get("BILIYTPLAYER_LOG")

    for case in doc["cases"]:
        name = case["name"]
        inp = case["input"]
        exp = case["expected"]
        captured: list[list[str]] = []

        class _FakeProc:
            def __init__(self, cmd, **_kw):
                captured.append(list(cmd))
                self.stdout = iter([])

            def poll(self):
                return None

            def wait(self, timeout=None):
                return 0

        def fake_isfile(p):
            if str(p).endswith("bili-ipc.lua"):
                return inp["lua_script_exists"]
            return orig_isfile(p)

        try:
            if inp["env_log"] is None:
                os.environ.pop("BILIYTPLAYER_LOG", None)
            else:
                os.environ["BILIYTPLAYER_LOG"] = inp["env_log"]

            with redirect_stdout(io.StringIO()), \
                 patch.object(app_log.sys, "frozen", inp["frozen"], create=True), \
                 patch.object(bcd.os.path, "isfile", side_effect=fake_isfile), \
                 patch.object(bcd, "_cleanup_stale_cookie_files", return_value=None), \
                 patch.object(bcd, "_quit_previous_mpv", return_value=True), \
                 patch.object(bcd, "_pause_browser_media", return_value=None), \
                 patch.object(bcd, "start_ipc_monitor", return_value=None), \
                 patch.object(bcd, "_wait_pipe_ready", return_value=True), \
                 patch.object(bcd.time, "sleep", return_value=None), \
                 patch.object(bcd.subprocess, "Popen", side_effect=lambda cmd, **kw: _FakeProc(cmd, **kw)):
                bcd.launch_player(
                    inp["player_path"],
                    inp["video_url"],
                    inp["title"],
                    audio_url=inp["audio_url"],
                    sessdata=inp["sessdata"],
                )
        finally:
            if orig_env_log is None:
                os.environ.pop("BILIYTPLAYER_LOG", None)
            else:
                os.environ["BILIYTPLAYER_LOG"] = orig_env_log

        r.check_eq(cat, f"{name}/popen_count", len(captured), 1)
        if not captured:
            continue
        cmd = captured[0]

        for exact in exp["must_contain_exact"]:
            r.check(cat, f"{name}/exact:{exact[:40]}", exact in cmd, f"missing in cmd={cmd!r}")
        for pref in exp["must_contain_prefixes"]:
            r.check(cat, f"{name}/prefix:{pref}", any(a.startswith(pref) for a in cmd), f"missing prefix in cmd={cmd!r}")
        for forbidden in exp["must_not_contain_substrings"]:
            r.check(cat, f"{name}/forbid:{forbidden}", not any(forbidden in a for a in cmd), f"forbidden found in cmd={cmd!r}")

        r.check_eq(cat, f"{name}/has_log_file", any(a.startswith("--log-file=") for a in cmd), exp["has_log_file"])
        r.check_eq(cat, f"{name}/has_lua_script", any(a.startswith("--script=") for a in cmd), exp["has_lua_script"])
        r.check_eq(cat, f"{name}/has_audio_file", any(a.startswith("--audio-file=") for a in cmd), exp["has_audio_file"])


def _hydrate_raw_yt_info(info: dict) -> dict:
    """Hydrate deterministic placeholder URLs into redacted raw/*.json in memory."""
    vid = info.get("id", "vid")
    for idx, f in enumerate(info.get("formats") or []):
        if isinstance(f, dict) and not f.get("url"):
            fid = f.get("format_id") or str(idx)
            proto = str(f.get("protocol") or "").lower()
            suffix = ".m3u8" if "m3u8" in proto else ""
            f["url"] = f"https://cdn.example/{vid}/{fid}{suffix}"
    for lang, tracks in (info.get("subtitles") or {}).items():
        if isinstance(tracks, list):
            for idx, t in enumerate(tracks):
                if isinstance(t, dict) and not t.get("url"):
                    ext = t.get("ext") or "vtt"
                    t["url"] = f"https://cdn.example/{vid}/sub/{lang}/{idx}.{ext}"
    return info


def verify_yt_device_profile(r: Runner) -> None:
    cat = "yt/device_profile"
    doc = _load_json("yt/device_profile.json")

    for case in doc["gpu_classify_cases"]:
        got = list(bcd._classify_gpu_hwdec(case["gpus"]))
        r.check_eq(cat, f"gpu/{case['name']}", got, case["expected"])

    for case in doc["virtual_gpu_filter_cases"]:
        filtered = [
            g for g in case["raw_gpus"]
            if not any(kw in g.lower() for kw in bcd._VIRTUAL_GPU_KEYWORDS)
        ]
        r.check_eq(cat, f"vgpu/{case['name']}/list", filtered, case["expected_physical"])
        r.check_eq(cat, f"vgpu/{case['name']}/hwdec", list(bcd._classify_gpu_hwdec(filtered)), case["expected_hwdec"])

    orig_profile = bcd._DEVICE_PROFILE
    try:
        for case in doc["profile_tier_cases"]:
            name = case["name"]
            exp = case["expected"]
            with patch.object(bcd, "_detect_display_info", return_value=(case["width"], case["height"], case["refresh_hz"])), \
                 patch.object(bcd, "_detect_gpu_names", return_value=list(case["gpus"])):
                prof = bcd.detect_device_profile(force_refresh=True)
            r.check_eq(
                cat,
                f"profile/{name}",
                {
                    "max_height": prof["max_height"],
                    "tier": prof["tier"],
                    "av1_hwdec": prof["av1_hwdec"],
                    "vp9_hwdec": prof["vp9_hwdec"],
                    "codec_weights": prof["codec_weights"],
                    "summary": prof["summary"],
                },
                exp,
            )
    finally:
        bcd._DEVICE_PROFILE = orig_profile

    for case in doc["ytdl_format_cases"]:
        got = bcd.build_ytdl_format(case["profile"])
        r.check_eq(cat, f"ytdl_fmt/{case['name']}", got, case["expected"])


def _assert_yt_pick_case(r: Runner, cat: str, name: str, got: dict, exp: dict) -> None:
    r.check_eq(cat, f"{name}/fallback", bool(got.get("fallback_ytdl")), exp["fallback_ytdl"])
    if exp["fallback_ytdl"]:
        r.check_eq(cat, f"{name}/reason", got.get("reason"), exp["reason"])
        r.check_eq(cat, f"{name}/title", got.get("title"), exp["title"])
    else:
        if "title" in exp:
            r.check_eq(cat, f"{name}/title", got.get("title"), exp["title"])
        if "video_format_id" in exp:
            r.check_eq(cat, f"{name}/format_id", (got.get("video_fmt") or {}).get("format_id"), exp["video_format_id"])
        r.check_eq(cat, f"{name}/video_url", got.get("video_url"), exp["video_url"])
        r.check_eq(cat, f"{name}/audio_url", got.get("audio_url"), exp["audio_url"])
        r.check_eq(cat, f"{name}/vdesc", got.get("vdesc"), exp["vdesc"])
        r.check_eq(cat, f"{name}/adesc", got.get("adesc"), exp["adesc"])
        r.check_eq(cat, f"{name}/sub_urls", got.get("sub_urls"), exp["sub_urls"])
        if "http_headers" in exp:
            r.check_eq(cat, f"{name}/http_headers", got.get("http_headers"), exp["http_headers"])


def verify_yt_pick_real(r: Runner) -> None:
    cat = "yt/pick_real"
    doc = _load_json("yt/pick_real.json")
    profiles = doc["profiles"]
    raw_cache: dict[str, dict] = {}

    for case in doc["cases"]:
        raw_rel = case["raw_file"]
        if raw_rel not in raw_cache:
            raw_cache[raw_rel] = _hydrate_raw_yt_info(_load_json(f"yt/{raw_rel}"))
        info = raw_cache[raw_rel]
        prof = profiles[case["profile"]]
        got = bcd.pick_yt_streams(info, prof)
        _assert_yt_pick_case(r, cat, case["name"], got, case["expected"])

    # Explicit BASELINE_DIFF.md invariant assertions
    lxb = raw_cache["raw/LXb3EKWsInQ.json"]
    f701 = next(f for f in lxb["formats"] if f.get("format_id") == "701")
    f337 = next(f for f in lxb["formats"] if f.get("format_id") == "337")
    eff_701 = round(float(f701["vbr"]) * 1.35, 1)
    eff_337 = round(float(f337["vbr"]) * 1.15, 1)
    r.check(
        cat,
        "baseline_diff/DIFF-1_4k_av1_narrow_margin_25kbps",
        eff_701 > eff_337 and 20.0 <= (eff_701 - eff_337) <= 30.0,
        f"eff_701={eff_701}, eff_337={eff_337}",
    )

    shorts = raw_cache["raw/CF2CI4xbUxw.json"]
    has_608 = any(f.get("width") == 608 and f.get("height") == 1080 for f in shorts["formats"])
    r.check(cat, "baseline_diff/DIFF-3_real_608x1080_rung_present", has_608, "missing 608x1080 in CF2CI4xbUxw")


def verify_yt_pick_synthetic(r: Runner) -> None:
    cat = "yt/pick_synthetic"
    doc = _load_json("yt/pick_synthetic.json")
    profiles = doc["profiles"]
    sample_4k60 = doc["sample_4k60_info"]

    for case in doc["cases"]:
        info = sample_4k60 if case.get("use_sample_4k60") else case["info"]
        prof = profiles[case["profile"]]
        got = bcd.pick_yt_streams(info, prof)
        _assert_yt_pick_case(r, cat, case["name"], got, case["expected"])


def verify_yt_throttle(r: Runner) -> None:
    cat = "yt/throttle"
    doc = _load_json("yt/throttle.json")
    r.check_eq(cat, "meta/origin_is_synthetic", doc.get("origin"), "synthetic")

    class _FakeCompleted:
        def __init__(self, stdout: str, returncode: int = 0):
            self.stdout = stdout
            self.stderr = ""
            self.returncode = returncode

    orig_cache = bcd._YT_THROTTLED
    try:
        for case in doc["range_plan_cases"]:
            name = case["name"]
            inp = case["input"]
            exp = case["expected"]
            bcd._YT_THROTTLED = None
            probed: list[tuple[str, int, int]] = []

            def fake_probe(url, start, end, _proxy, _headers=None):
                probed.append((url, start, end))
                return 206

            payload = json.dumps({
                "requested_formats": [{
                    "vcodec": "vp9",
                    "url": inp["url"],
                    "filesize": inp["filesize"],
                    "filesize_approx": inp["filesize_approx"],
                }]
            })
            with patch.object(bcd, "_run_silent", return_value=_FakeCompleted(payload)), \
                 patch.object(bcd, "_probe_url_range", side_effect=fake_probe), \
                 patch.object(bcd, "build_ytdl_format", return_value="best"):
                bcd._yt_is_throttled("yt-dlp.exe", "https://youtu.be/dQw4w9WgXcQ", "", "")

            if exp["should_probe"]:
                r.check_eq(cat, f"range/{name}", probed, [(inp["url"], exp["start"], exp["end"])])
            else:
                r.check_eq(cat, f"range/{name}/skipped", probed, [])
                r.check_eq(cat, f"range/{name}/not_cached", bcd._YT_THROTTLED, None)

        for case in doc["status_decision_cases"]:
            name = case["name"]
            exp = case["expected"]
            bcd._YT_THROTTLED = None
            payload = json.dumps({
                "requested_formats": [{
                    "vcodec": "vp9",
                    "url": "https://cdn.example/v10m",
                    "filesize": 10 * 1024 * 1024,
                }]
            })
            with patch.object(bcd, "_run_silent", return_value=_FakeCompleted(payload)), \
                 patch.object(bcd, "_probe_url_range", return_value=case["status"]), \
                 patch.object(bcd, "build_ytdl_format", return_value="best"), \
                 patch.object(bcd.time, "time", return_value=500.0):
                got = bcd._yt_is_throttled("yt-dlp.exe", "https://youtu.be/dQw4w9WgXcQ", "", "")
            r.check_eq(cat, f"status/{name}/throttled", got, exp["throttled"])
            r.check_eq(cat, f"status/{name}/cached", bcd._YT_THROTTLED is not None, exp["cached"])

        for seq in doc["cache_sequences"]:
            sname = seq["name"]
            bcd._YT_THROTTLED = None
            for idx, step in enumerate(seq["steps"]):
                called = [0]

                def fake_probe(_url, _s, _e, _p, _h=None, st=step["probe_status"]):
                    called[0] += 1
                    return st

                payload = json.dumps({
                    "requested_formats": [{
                        "vcodec": "vp9",
                        "url": "https://cdn.example/vseq",
                        "filesize": step["filesize"],
                    }]
                })
                with patch.object(bcd, "_run_silent", return_value=_FakeCompleted(payload)), \
                     patch.object(bcd, "_probe_url_range", side_effect=fake_probe), \
                     patch.object(bcd, "build_ytdl_format", return_value="best"), \
                     patch.object(bcd.time, "time", return_value=step["time"]):
                    got = bcd._yt_is_throttled(
                        "yt-dlp.exe",
                        "https://youtu.be/dQw4w9WgXcQ",
                        step["ytdlp_proxy"],
                        step["probe_proxy"],
                    )
                r.check_eq(cat, f"seq/{sname}#{idx}/throttled", got, step["expected_throttled"])
                r.check_eq(cat, f"seq/{sname}#{idx}/probed", called[0] > 0, step["expected_probe_called"])
    finally:
        bcd._YT_THROTTLED = orig_cache


def verify_yt_launch(r: Runner) -> None:
    cat = "yt/launch_yt"
    doc = _load_json("yt/launch_yt.json")
    orig_isfile = bcd.os.path.isfile
    orig_env_log = os.environ.get("BILIYTPLAYER_LOG")

    def _run_launch(inp: dict, *, direct: bool) -> list[str]:
        captured: list[list[str]] = []

        class _FakeProc:
            def __init__(self, cmd, **_kw):
                captured.append(list(cmd))
                self.stdout = iter([])

            def poll(self):
                return None

            def wait(self, timeout=None):
                return 0

        def fake_isfile(p):
            sp = str(p)
            if sp.endswith("bili-ipc.lua"):
                return inp["lua_script_exists"]
            if sp.endswith("yt-dlp.exe"):
                return True
            return orig_isfile(p)

        try:
            if inp["env_log"] is None:
                os.environ.pop("BILIYTPLAYER_LOG", None)
            else:
                os.environ["BILIYTPLAYER_LOG"] = inp["env_log"]

            hdrs = dict(inp.get("http_headers") or []) if direct else None
            with redirect_stdout(io.StringIO()), \
                 patch.object(app_log.sys, "frozen", inp["frozen"], create=True), \
                 patch.object(bcd.os.path, "isfile", side_effect=fake_isfile), \
                 patch.object(bcd, "_cleanup_stale_cookie_files", return_value=None), \
                 patch.object(bcd, "_quit_previous_mpv", return_value=True), \
                 patch.object(bcd, "_pause_browser_media", return_value=None), \
                 patch.object(bcd, "start_ipc_monitor", return_value=None), \
                 patch.object(bcd, "_wait_pipe_ready", return_value=True), \
                 patch.object(bcd.time, "sleep", return_value=None), \
                 patch.object(bcd.subprocess, "Popen", side_effect=lambda cmd, **kw: _FakeProc(cmd, **kw)):
                bcd.launch_player(
                    inp["player_path"],
                    inp["video_url"],
                    inp["title"],
                    audio_url=inp.get("audio_url"),
                    sessdata=None,
                    http_headers=hdrs,
                    http_proxy=inp.get("http_proxy"),
                    direct=direct,
                    ytdl_format=inp.get("ytdl_format"),
                    sub_urls=inp.get("sub_urls"),
                    ytdlp_proxy=inp.get("ytdlp_proxy"),
                    skip_throttle_probe=True,
                    force_android=bool(inp.get("force_android", False)),
                )
        finally:
            if orig_env_log is None:
                os.environ.pop("BILIYTPLAYER_LOG", None)
            else:
                os.environ["BILIYTPLAYER_LOG"] = orig_env_log
        return captured[0] if captured else []

    for mode_key, is_direct in (("yt_direct_cases", True), ("yt_fallback_cases", False)):
        for case in doc[mode_key]:
            name = case["name"]
            inp = case["input"]
            exp = case["expected"]
            cmd = _run_launch(inp, direct=is_direct)
            r.check(cat, f"{name}/popen", len(cmd) > 0, "launch_player did not spawn mpv")
            for exact in exp["must_contain_exact"]:
                r.check(cat, f"{name}/exact:{exact[:40]}", exact in cmd, f"missing in cmd={cmd!r}")
            for pref in exp["must_contain_prefixes"]:
                r.check(cat, f"{name}/prefix:{pref}", any(a.startswith(pref) for a in cmd), f"missing prefix in cmd={cmd!r}")
            for forbidden in exp["must_not_contain_substrings"]:
                r.check(cat, f"{name}/forbid:{forbidden!r}", not any(forbidden in a for a in cmd), f"forbidden found in cmd={cmd!r}")
            r.check_eq(cat, f"{name}/has_log_file", any(a.startswith("--log-file=") for a in cmd), exp["has_log_file"])
            r.check_eq(cat, f"{name}/has_lua_script", any(a.startswith("--script=") for a in cmd), exp["has_lua_script"])

    orig_proc = bcd._MPV_PROC
    try:
        for case in doc["early_exit_filter_cases"]:
            name = case["name"]
            inp = case["input"]
            exp = case["expected"]
            emitted: list[str] = []

            class _FakeDrainProc:
                def __init__(self, lines, rc):
                    self.stdout = iter([ln + "\n" for ln in lines])
                    self._rc = rc

                def wait(self, timeout=None):
                    return self._rc

            proc = _FakeDrainProc(inp["lines"], inp["exit_code"])
            bcd._MPV_PROC = proc
            evt = threading.Event()
            tail: deque = deque(maxlen=50)
            with patch.object(bcd.time, "time", return_value=100.0 + inp["elapsed_secs"]):
                bcd._drain_mpv_output(proc, tail, 100.0, emitted.append, evt)

            r.check_eq(cat, f"early_exit/{name}/reported", len(emitted) > 0, exp["reported"])
            if exp["reported"]:
                r.check(
                    cat,
                    f"early_exit/{name}/code",
                    f"(code={exp['code_str']})" in emitted[0],
                    f"got {emitted!r}",
                )
                got_summary = emitted[1].strip() if len(emitted) > 1 else ""
                r.check_eq(cat, f"early_exit/{name}/summary", got_summary, exp["summary"])
    finally:
        bcd._MPV_PROC = orig_proc


def main() -> int:
    r = Runner()
    verify_bili_nav(r)
    verify_bili_view(r)
    verify_bili_season(r)
    verify_bili_media(r)
    verify_bili_playurl(r)
    verify_bili_dash_pick(r)
    verify_common_wbi(r)
    verify_common_link(r)
    verify_common_protocol(r)
    verify_common_proxy(r)
    verify_common_qr(r)
    verify_common_episode(r)
    verify_common_launch_bili(r)
    bili_common_pass = r.passed
    bili_common_fail = r.failed

    verify_yt_device_profile(r)
    verify_yt_pick_real(r)
    verify_yt_pick_synthetic(r)
    verify_yt_throttle(r)
    verify_yt_launch(r)
    yt_pass = r.passed - bili_common_pass
    yt_fail = r.failed - bili_common_fail

    print(f"=== BiliYTPlayer Python Baseline Parity (v{version.VERSION}) ===")
    for cat, (p, f) in r.cat_stats.items():
        print(f"  {cat:<20s} PASS={p:<4d} FAIL={f}")
    print(f"SUBTOTAL (bili+common): PASS={bili_common_pass} FAIL={bili_common_fail}")
    print(f"SUBTOTAL (yt):          PASS={yt_pass} FAIL={yt_fail}")
    print(f"TOTAL: PASS={r.passed} FAIL={r.failed}")
    return 0 if r.failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
