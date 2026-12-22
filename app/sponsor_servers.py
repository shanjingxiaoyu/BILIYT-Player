"""Community SponsorBlock: verified HTTPS reads, catalog, selection and background probes."""
from __future__ import annotations

import hashlib
import http.client
import ipaddress
import json
import math
import os
import queue
import re
import socket
import ssl
import threading
import time
from contextlib import closing
from datetime import datetime
from pathlib import Path
from urllib.parse import urlsplit

from PySide6.QtCore import QObject, QTimer, Signal

CATALOG = 'https://nkbe.top/bilisponsorblock/servers.v4.json'
SNAPSHOT = Path(__file__).with_name('servers.v4.json')
PERIODS = (-1, 0, 1, 3, 7, 30)  # manual, at startup, or days
MAX_BYTES = 2 * 1024 * 1024


def _public(ip):
    return ip.is_global and not ip.is_multicast


def normalize_url(value):
    """Accept HTTPS base URLs (including a path prefix), never credentials or queries."""
    if not isinstance(value, str):
        return ''
    value = value.strip().rstrip('/')
    if len(value) > 512 or re.search(r'[\s\\?#@%\x00-\x1f]', value):
        return ''
    try:
        parts = urlsplit(value)
        host = (parts.hostname or '').rstrip('.').encode('idna').decode('ascii').lower()
        if parts.scheme != 'https' or not host or parts.port == 0 or parts.netloc.endswith(':'):
            return ''
        if not re.fullmatch(r'[/\w.~-]*', parts.path, re.ASCII) or '..' in parts.path.split('/'):
            return ''
        try:
            ip = ipaddress.ip_address(host)
        except ValueError:
            if ('.' not in host or host.endswith(('.localhost', '.local', '.internal', '.lan', '.home.arpa'))
                    or host in ('bsbsb.top', 'www.bsbsb.top') or not host[-1].isalpha()
                    or any(not re.fullmatch(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', s)
                           for s in host.split('.'))):
                return ''
        else:
            if not _public(ip):
                return ''
            host = f'[{ip}]' if ip.version == 6 else str(ip)
        port = f':{parts.port}' if parts.port not in (None, 443) else ''
        return f'https://{host}{port}{parts.path}'
    except (ValueError, UnicodeError):
        return ''


def parse_catalog(data):
    if (not isinstance(data, dict) or data.get('schemaVersion') != 4
            or not isinstance(data.get('servers'), list) or len(data['servers']) > 256):
        raise ValueError('清单版本或格式异常')
    nodes = {}
    for item in data['servers']:
        if not isinstance(item, dict):
            continue
        url = normalize_url(item.get('url'))
        if not url or url in nodes:
            continue
        provider = item.get('provider')
        name = provider.get('name') if isinstance(provider, dict) else provider
        stack = item.get('ipStack')
        nodes[url] = dict(url=url, role='primary' if item.get('role') == 'primary' else 'mirror',
                          region=str(item.get('region') or '')[:64], mode=str(item.get('mode') or '')[:32],
                          ipStack=stack if stack in ('IPv4', 'IPv6', 'All') else 'Unknown',
                          provider=str(name or item.get('owner') or '')[:64])
    if not nodes:
        raise ValueError('无有效节点')
    return dict(schemaVersion=4, updatedAt=str(data.get('updatedAt') or '')[:10], servers=list(nodes.values()))


def _connect(address, timeout, source_address=None):
    # Connect to the exact validated DNS answer. TLS still verifies the original hostname.
    host, port = address
    end = time.monotonic() + timeout
    error = OSError('无可用地址')
    for family, kind, proto, _, target in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM):
        ip = ipaddress.ip_address(target[0])
        # Some desktop proxies return RFC 2544 fake DNS answers for public hostnames.
        if not _public(ip) and ip not in ipaddress.ip_network('198.18.0.0/15'):
            continue
        remaining = end - time.monotonic()
        if remaining <= 0:
            raise TimeoutError()
        sock = socket.socket(family, kind, proto)
        try:
            sock.settimeout(remaining)
            sock.connect(target)
            return sock
        except OSError as exc:
            sock.close()
            error = exc
    raise error


class Client(http.client.HTTPSConnection):
    """One origin per connection. No cookies, redirects, system auth or B站 session."""
    def __init__(self, url):
        parts = urlsplit(url)
        super().__init__(parts.hostname, parts.port, timeout=4)
        self._create_connection = _connect
        self.prefix = parts.path

    def get(self, path='', timeout=4, *, allow_empty=False):
        # The socket timeout alone applies per read, not to DNS or the whole response.
        if allow_empty:  # playback has its own shared deadline
            return self._get(path, timeout, allow_empty)
        return _bounded(lambda: self._get(path, timeout, False), timeout)

    def _get(self, path, timeout, allow_empty):
        self.timeout = timeout
        if self.sock:
            self.sock.settimeout(timeout)
        self.request('GET', self.prefix + path, headers={'User-Agent': 'BiliYTPlayer/1', 'Accept': '*/*'})
        with self.getresponse() as response:
            data = response.read(MAX_BYTES + 1)
            if len(data) > MAX_BYTES or response.headers.get_content_type() == 'text/html' or data.lstrip().startswith(b'<'):
                raise ValueError('响应格式异常')
            if allow_empty and response.status == 404:
                # An empty hash bucket is a valid miss; never accept an HTML error page.
                return []
            if response.status != 200:
                raise ValueError(f'HTTP {response.status}')
            if path == '/api/ready':
                return None
            return json.loads(data)


def validate_bucket(data):
    if not isinstance(data, list) or not all(
        isinstance(row, dict) and isinstance(row.get('videoID'), str) and
        isinstance(row.get('segments'), list) and all(isinstance(s, dict) for s in row['segments'])
        for row in data
    ):
        raise ValueError('片段接口格式异常')
    return data


def query_node(url, bvid, cid, timeout):
    prefix = hashlib.sha256(bvid.encode('utf-8')).hexdigest()[:4]
    with closing(Client(url)) as client:
        rows = validate_bucket(client.get('/api/skipSegments/' + prefix, timeout, allow_empty=True))
    result = []
    for row in rows:
        if row['videoID'] != bvid:
            continue
        for item in row['segments']:
            if str(item.get('cid') or '') != str(cid):
                continue
            pair = item.get('segment')
            if (not isinstance(pair, list) or len(pair) < 2 or
                    not all(type(x) in (float, int) and math.isfinite(x) and x >= 0 for x in pair[:2])):
                continue
            result.append(dict(start=pair[0], end=pair[1], cid=str(cid),
                               category=str(item.get('category') or ''), actionType=str(item.get('actionType') or 'skip'),
                               uuid=str(item.get('UUID') or '')))
    return result


def probe(url):
    result = {'status': 'fail'}
    try:
        with closing(Client(url)) as client:
            start = time.monotonic()
            client.get('/api/ready')
            result['ready'] = round((time.monotonic() - start) * 1000)
            start = time.monotonic()
            validate_bucket(client.get('/api/skipSegments/0000'))
            result.update(status='ok', latency=round((time.monotonic() - start) * 1000))
    except TimeoutError:
        result['error'] = '超时'
    except ssl.SSLError:
        result['error'] = 'TLS 错误'
    except (ValueError, RecursionError) as exc:
        result['error'] = str(exc) if str(exc).startswith('HTTP ') else '接口异常'
    except (OSError, http.client.HTTPException):
        result['error'] = '连接失败'
    return result


def _read(path):
    try:
        obj = json.loads(path.read_text(encoding='utf-8'))
        return obj if isinstance(obj, dict) else {}
    except (OSError, ValueError, RecursionError):
        return {}


def _write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix('.tmp')
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding='utf-8')
    os.replace(tmp, path)


def _stamp(value):
    return datetime.fromtimestamp(value).strftime('%Y-%m-%d %H:%M') if value else '尚未测速'


def _bounded(fn, seconds):
    """Bound wall time even when getaddrinfo or a trickling response ignores socket timeouts."""
    output = queue.Queue(1)

    def run():
        try:
            output.put(fn())
        except Exception as exc:
            output.put(exc)
    threading.Thread(target=run, daemon=True).start()
    try:
        value = output.get(timeout=seconds)
    except queue.Empty:
        raise TimeoutError() from None
    if isinstance(value, Exception):
        raise value
    return value


class SponsorServers(QObject):
    changed = Signal()
    progress = Signal(int, int, bool)

    def __init__(self, directory, legacy_url='', log=None):
        super().__init__()
        self.log = log or (lambda msg: None)
        self.lock = threading.RLock()
        self.closed = threading.Event()
        self.path = Path(directory) / 'sponsor_servers.json'
        self.cache = Path(directory) / 'sponsor_servers_cache.json'
        cfg = _read(self.path)
        old = normalize_url(legacy_url) if not self.path.exists() else ''
        url = normalize_url(cfg.get('url', old))
        manual = cfg.get('mode', 'manual' if old else 'auto') == 'manual' and url
        period = cfg.get('period', 7)
        self.cfg = dict(mode='manual' if manual else 'auto', url=url, period=period if period in PERIODS else 7)
        if not cfg:
            try:
                _write(self.path, self.cfg)
            except OSError:
                self.log('[!] 无法保存服务器配置，本次仍可使用')
        cached = _read(self.cache)
        try:
            self.catalog = parse_catalog(cached.get('catalog'))
            self.source = '本地缓存'
        except ValueError:
            cached = {}
            self.source = '内置清单'
            try:
                self.catalog = parse_catalog(_read(SNAPSHOT))
            except ValueError:
                self.catalog = {'servers': [], 'updatedAt': '', 'schemaVersion': 4}
        valid = set(self.urls()) | {url}
        self.results = {}
        records = cached.get('results')
        if isinstance(records, dict):
            for key, entry in records.items():
                if (key and key in valid and isinstance(entry, dict) and entry.get('status') in ('ok', 'fail')
                        and all(type(entry.get(k, 0)) is int and 0 <= entry.get(k, 0) < 100000 for k in ('latency', 'ready'))
                        and (entry['status'] != 'ok' or 'latency' in entry)):
                    self.results[key] = {k: entry[k] for k in ('status', 'latency', 'ready', 'error') if k in entry}
        ranking = cached.get('ranking')
        self.ranking = [u for u in ranking if u in self.urls()] if isinstance(ranking, list) else []
        last = cached.get('last')
        self.last = last if type(last) in (int, float) and 0 < last <= time.time() and self.ranking else 0
        self.stale = bool(cached.get('stale'))
        self.temporary = ''
        self.message = ''
        self.job = ''
        self.pending = set()
        self.done = self.total = 0
        self.enabled = False
        self.started = False
        self.retry_at = 0
        self.timer = QTimer(self)
        self.timer.setInterval(60000)
        self.timer.timeout.connect(self.tick)

    def urls(self):
        return [s['url'] for s in self.catalog['servers']]

    def _ordered(self):
        def score(node):
            r = self.results.get(node['url'], {})
            return (r.get('status') == 'fail', r.get('latency', math.inf), node['role'] != 'primary')
        return [s['url'] for s in sorted(self.catalog['servers'], key=score)]

    def _candidates(self):
        ordered = self._ordered()
        preferred = [self.cfg['url']] if self.cfg['mode'] == 'manual' else []
        return list(dict.fromkeys(preferred + self.ranking + ordered))

    def snapshot(self):
        with self.lock:
            cfg = self.cfg.copy()
            choices = self._candidates()
            current = self.temporary or (choices[0] if choices else '')
            nodes = {s['url']: s for s in self.catalog['servers']}

            def row(url):
                item = dict(nodes.get(url, {'url': url}), **self.results.get(url, {}))
                if url in self.pending:
                    item['status'] = 'testing'
                return item
            days = cfg['period']
            next_test = ('已停用' if not self.enabled else '仅手动' if days == -1 else
                         _stamp(self.retry_at) if self.retry_at > time.time() else
                         '下次启动' if days == 0 else _stamp(self.last + days * 86400) if self.last else '待测速')
            return dict(**cfg, current=row(current), temporary=bool(self.temporary),
                        best=self.ranking[0] if self.ranking else '', last=_stamp(self.last), nextTest=next_test,
                        stale=self.stale, source=self.source, updatedAt=self.catalog['updatedAt'], message=self.message,
                        nodes=[row(u) for u in self._ordered()], job=self.job, done=self.done, total=self.total)

    def save(self, data):
        mode, period = data.get('mode'), data.get('period')
        url = normalize_url(data.get('url'))
        if mode not in ('auto', 'manual') or period not in PERIODS:
            return {'ok': False, 'msg': '请选择有效的模式和周期'}
        if mode == 'manual' and not url:
            return {'ok': False, 'msg': '请输入有效的 HTTPS 服务器地址'}
        with self.lock:
            cfg = dict(mode=mode, url=url, period=int(period))
            try:
                _write(self.path, cfg)
            except OSError:
                return {'ok': False, 'msg': '保存失败，请检查文件权限'}
            self.cfg = cfg
            self.temporary = ''
        self.changed.emit()
        return {'ok': True, 'msg': '已保存，下一个视频生效'}

    def _persist(self):
        try:
            keep = self.urls() + [self.cfg['url']]
            _write(self.cache, dict(catalog=self.catalog, ranking=self.ranking, last=self.last,
                                    results={u: self.results[u] for u in keep if u in self.results}, stale=self.stale))
        except OSError:
            self.message = '缓存写入失败，本次结果仍可用'

    def set_enabled(self, enabled):
        self.enabled = bool(enabled)
        if self.enabled:
            self.timer.start()
            self.tick()
        else:
            self.timer.stop()
        self.changed.emit()

    def tick(self):
        with self.lock:
            now, days = time.time(), self.cfg['period']
            if not self.enabled or days == -1 or self.job or now < self.retry_at:
                return
            if (not self.last or self.stale or (days == 0 and not self.started) or
                    (days > 0 and now >= self.last + days * 86400)):
                self.start('all', automatic=True)

    def close(self):
        self.timer.stop()
        self.closed.set()

    def start(self, job, url='', automatic=False):
        url = normalize_url(url)
        if job == 'single' and not url:
            return {'ok': False, 'msg': '请输入有效的 HTTPS 服务器地址'}
        with self.lock:
            if self.job or self.closed.is_set():
                return {'ok': False, 'msg': '已有任务在运行'}
            self.job, self.message = job, ''
            self.done = self.total = 0
        self.changed.emit()
        threading.Thread(target=self._run, args=(job, url, automatic), daemon=True).start()
        return {'ok': True, 'msg': ''}

    def _refresh(self):
        try:
            with closing(Client(CATALOG)) as client:
                catalog = parse_catalog(client.get())
        except Exception:
            with self.lock:
                self.message = '在线清单不可用，继续使用已有清单'
            return
        with self.lock:
            self.source = '在线清单'
            self.catalog = catalog
            self.ranking = [u for u in self.ranking if u in self.urls()]
            if not self.ranking:
                self.last = 0
            if self.temporary not in self.urls():
                self.temporary = ''
            self.results = {u: r for u, r in self.results.items() if u in self.urls() or u == self.cfg['url']}

    def _run(self, job, url, automatic):
        def cancelled():
            return self.closed.is_set() or (automatic and not self.enabled)

        try:
            if job != 'single':
                self._refresh()
            if job == 'refresh' or cancelled():
                return
            with self.lock:
                targets = [url] if job == 'single' else self.urls()
                if job == 'all' and self.cfg['mode'] == 'manual' and self.cfg['url'] not in targets:
                    targets.append(self.cfg['url'])
                self.total = len(targets)
                self.pending = set(targets)
            self.changed.emit()
            work = iter(targets)
            completed = queue.Queue()

            def worker():
                while not cancelled():
                    with self.lock:
                        node = next(work, None)
                    if not node:
                        return
                    try:
                        result = probe(node)
                    except Exception:
                        result = dict(status='fail', error='测速失败')
                    completed.put((node, result))

            for _ in range(min(8, self.total)):
                threading.Thread(target=worker, daemon=True).start()
            while self.done < self.total:
                if cancelled():
                    return
                try:
                    node, result = completed.get(timeout=0.2)
                except queue.Empty:
                    continue
                with self.lock:
                    self.results[node] = result
                    self.pending.discard(node)
                    self.done += 1
                self.progress.emit(self.done, self.total, False)
                self.changed.emit()
            with self.lock:
                good = [u for u in self._ordered() if self.results.get(u, {}).get('status') == 'ok']
                if good:
                    self.ranking = good
                if job == 'all':
                    self.started = True
                    self.stale = not good
                    if good:
                        self.last = time.time()
                        self.retry_at = 0
                    else:
                        self.retry_at = time.time() + 3600
                        self.message = '本轮无可用社区节点，保留上次有效排名'
                else:
                    r = self.results[url]
                    detail = f"片段查询 {r['latency']} ms" if r['status'] == 'ok' else r.get('error', '失败')
                    self.message = f"{url} · {detail}"
                    if not good and url in self.ranking:
                        self.stale = True
        finally:
            with self.lock:
                self.pending.clear()
                self.job = ''
                if not cancelled():
                    self._persist()
            if not self.closed.is_set():
                self.progress.emit(self.done, self.total, True)
                self.changed.emit()

    def fetch(self, bvid, cid, timeout=2.5):
        if not bvid or not cid or self.closed.is_set():
            return []
        budget = min(2.5, max(0.05, float(timeout or 2.5)))
        deadline = time.monotonic() + budget
        with self.lock:
            choices, cfg = self._candidates()[:2], self.cfg
        for index, url in enumerate(choices):
            remaining = deadline - time.monotonic()
            if remaining <= 0 or self.closed.is_set():
                break
            seconds = remaining * 0.6 if not index and len(choices) > 1 else remaining
            try:
                rows = _bounded(lambda u=url, t=seconds: query_node(u, bvid, cid, t), seconds)
            except Exception as exc:
                self.log(f'[!] 跳过服务器 {url} 查询失败：{type(exc).__name__}')
                continue
            with self.lock:
                if self.cfg is cfg and not self.closed.is_set():
                    was_temporary = self.temporary
                    self.temporary = url if index and cfg['mode'] == 'manual' else ''
                    if index and cfg['mode'] == 'auto' and url in self.urls():
                        self.ranking = [url] + [u for u in self.ranking if u != url]
                        self._persist()
                    if index or was_temporary:
                        self.changed.emit()
            return rows
        return []
