"""Offline regression tests for community server discovery, routing and playback."""
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from PySide6.QtCore import QCoreApplication

from app import sponsor_servers as sb

A, B, C = ('https://' + key + '.example.org' for key in ('a', 'b', 'c'))
CATALOG = {'schemaVersion': 4, 'updatedAt': '2026-12-17', 'servers': [
    {'url': A, 'role': 'primary', 'ipStack': 'All'},
    {'url': B, 'role': 'mirror', 'mode': 'read-only', 'ipStack': 'IPv4'},
    {'url': C, 'ipStack': 'IPv6'}]}
BV, CID = 'BV12nSczHEFQ', 44646009592
SEG = dict(segment=[362.663, 489.98], category='sponsor', actionType='skip', cid=str(CID), UUID='x')


def ok(n):
    return dict(status='ok', ready=100 - n, latency=n)


class ServerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = QCoreApplication.instance() or QCoreApplication([])

    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.root = Path(d.name)
        self.manager = sb.SponsorServers(self.root, 'https://bsbsb.top/')
        self.addCleanup(self.manager.close)
        self.manager.catalog = sb.parse_catalog(CATALOG)

    def run_job(self, job='all', url='', result=None, catalog=CATALOG):
        m = self.manager
        with patch.object(sb.Client, 'get', return_value=catalog), patch.object(sb, 'probe', side_effect=(
                result or (lambda u: {A: ok(40), B: ok(15), C: {'status': 'fail'}}[u]))):
            self.assertTrue(m.start(job, url)['ok'])
            end = time.monotonic() + 3
            while m.snapshot()['job'] and time.monotonic() < end:
                time.sleep(.005)
            self.assertFalse(m.snapshot()['job'])
        self.app.processEvents()

    def test_public_https_only(self):
        for bad in ('http://foo.com', 'https://user@a.org', 'https://localhost', 'https://a.local',
                    'https://[::1]', 'https://127.0.0.1', 'https://10.0.0.1', A + '?test', A + '#test', 'https://a.org:70000'):
            self.assertFalse(sb.normalize_url(bad), bad)
        self.assertEqual(sb.normalize_url(' HTTPS://A.EXAMPLE.ORG:443/api/ '), A + '/api')
        with patch('socket.getaddrinfo', return_value=[(2, 1, 6, '', ('192.168.0.1', 443))]):
            with self.assertRaises(OSError):
                sb._connect(('a.example.org', 443), 2)

    def test_catalog_dedup_and_invalid(self):
        data = dict(CATALOG, servers=CATALOG['servers'] + [{'url': A + '/'}, None, {'url': 'https://[::1]'}])
        self.assertEqual(len(sb.parse_catalog(data)['servers']), 3)
        for value in (None, [], {}, dict(CATALOG, servers=[]), dict(CATALOG, schemaVersion=3)):
            with self.assertRaises(ValueError):
                sb.parse_catalog(value)
        self.assertTrue(sb.parse_catalog(sb._read(sb.SNAPSHOT))['servers'])

    def test_migration_once_and_no_clobber(self):
        m = self.manager
        self.assertEqual(m.cfg, {'mode': 'auto', 'period': 7, 'url': ''})
        custom = sb.SponsorServers(self.root / 'custom', A + '/')
        self.assertEqual(custom.cfg['mode'], 'manual')
        self.assertTrue(custom.save(dict(mode='manual', url=B, period=3))['ok'])
        self.assertFalse(custom.save(dict(mode='manual', url='http://localhost', period=1))['ok'])
        self.assertEqual(sb.SponsorServers(self.root / 'custom', C).cfg, custom.cfg)

    def test_hash_collision_and_cid(self):
        data = [dict(videoID='BVwrong', segments=[SEG]),
                dict(videoID=BV, segments=[dict(SEG, cid=CID+1), SEG, dict(SEG, cid=None)])]
        with patch.object(sb.Client, 'get', return_value=data) as get:
            rows = sb.query_node(A, BV, CID, 1)
            self.assertEqual(len(rows), 1)
            self.assertEqual((rows[0]['start'], rows[0]['end'], rows[0]['uuid']), (362.663, 489.98, 'x'))
            self.assertEqual(get.call_args.args[0], '/api/skipSegments/' + sb.hashlib.sha256(BV.encode()).hexdigest()[:4])
            self.assertFalse(sb.query_node(A, BV, CID + 2, 1))

    def test_404_empty_not_html(self):
        c = sb.Client(A)
        with patch.object(c, 'request'), patch.object(c, 'getresponse') as response:
            r = response.return_value.__enter__.return_value
            r.status = 404
            r.read.return_value = b''
            self.assertEqual(c.get('/api/skipSegments/1234', allow_empty=True), [])
            for code, body in ((404, b'<html>not found'), (200, b'not json'), (500, b'[]')):
                r.status, r.read.return_value = code, body
                with self.assertRaises(ValueError):
                    c.get('/api/skipSegments/1234', allow_empty=True)

    def test_probe_protocol(self):
        with patch.object(sb.Client, 'get', side_effect=[None, []]) as get:
            self.assertEqual(sb.probe(A)['status'], 'ok')
            self.assertEqual([call.args[0] for call in get.call_args_list], ['/api/ready', '/api/skipSegments/0000'])
        for responses in ([TimeoutError()], [None, {}], [None, ['bad']], [None, [dict(videoID=BV, segments={})]]):
            with patch.object(sb.Client, 'get', side_effect=responses):
                self.assertEqual(sb.probe(A)['status'], 'fail')

    def test_rank_cache_and_removal(self):
        m = self.manager
        self.run_job()
        self.assertEqual(m.ranking, [B, A])
        loaded = sb.SponsorServers(self.root)
        self.assertEqual(loaded.ranking, [B, A])
        self.assertEqual(loaded.last, m.last)
        self.run_job('refresh', catalog={'schemaVersion': 4, 'servers': [{'url': A}]})
        self.assertEqual(m._candidates(), [A])
        self.run_job('refresh', catalog={})
        self.assertEqual(sb.SponsorServers(self.root).urls(), [A])
        m.cache.write_text('{', encoding='utf8')
        self.assertEqual(sb.SponsorServers(self.root).source, '内置清单')

    def test_all_failed_keeps_previous_rank_and_time(self):
        self.run_job(result=lambda _: ok(5))
        self.assertEqual(self.manager.ranking[0], A)
        last = self.manager.last
        self.run_job(result=lambda _: dict(status='fail', error='超时'))
        m = sb.SponsorServers(self.root)
        self.assertTrue(m.stale)
        self.assertEqual(m.last, last)
        self.assertEqual(m.ranking[0], A)

    def test_temporary_override_and_no_data(self):
        m = self.manager
        self.run_job()
        m.save(dict(mode='manual', url=C, period=-1))
        with patch.object(sb, 'query_node', side_effect=[TimeoutError(), [SEG], []]) as q:
            self.assertEqual(m.fetch(BV, CID), [SEG])
            self.assertEqual(m.snapshot()['current']['url'], B)
            self.assertTrue(m.snapshot()['temporary'])
            self.assertEqual(m.fetch(BV, CID), [])
            self.assertEqual([call.args[0] for call in q.call_args_list], [C, B, C])
            self.assertFalse(m.snapshot()['temporary'])
        self.assertEqual(sb.SponsorServers(self.root).cfg['url'], C)

    def test_budget_and_auto_failover(self):
        m = self.manager
        with patch.object(sb, 'query_node', side_effect=[ValueError(), []]) as q:
            m.fetch(BV, CID)
            self.assertEqual(q.call_count, 2)
            self.assertEqual(m.snapshot()['current']['url'], B)
        with patch.object(sb, 'query_node', side_effect=lambda *_: time.sleep(.5)) as q:
            start = time.monotonic()
            self.assertFalse(m.fetch(BV, CID, .12))
            self.assertLess(time.monotonic() - start, .3)
            self.assertEqual(q.call_count, 2)

    def test_schedule(self):
        m = self.manager
        with patch.object(m, 'start') as start:
            m.set_enabled(False)
            m.tick()
            start.assert_not_called()
            m.set_enabled(True)
            start.assert_called_once_with('all', automatic=True)
            for days in [1, 3, 7, 30]:
                m.cfg['period'] = days
                m.last = time.time() - days * 86400 + 2
                start.reset_mock()
                m.tick()
                start.assert_not_called()
                m.last -= 3
                m.tick()
                start.assert_called_once()
            m.cfg['period'] = -1
            start.reset_mock()
            m.tick()
            start.assert_not_called()
            m.cfg['period'] = 0
            m.tick()
            m.started = True
            m.tick()
            start.assert_called_once()

    def test_closed_or_busy(self):
        m = self.manager
        m.job = 'all'
        self.assertFalse(m.start('all')['ok'])
        m.job = ''
        m.close()
        self.assertFalse(m.start('all')['ok'])
        with patch.object(sb, 'query_node') as q:
            self.assertFalse(m.fetch(BV, CID))
            q.assert_not_called()

    def test_playback_bridge_disabled_and_filters(self):
        from ui import bridge
        with patch.object(bridge, 'CONFIG_DIR', self.root), patch.object(bridge, 'ENV_PATH', self.root / '.env'):
            ui = bridge.UiBridge()
            ui.sponsor_cfg['enabled'] = False
            with patch.object(sb.Client, 'get', return_value=[dict(videoID=BV, segments=[
                    SEG, dict(SEG, actionType='poi'), dict(SEG, actionType='full'),
                    dict(SEG, segment=[20, 20.1]), dict(SEG, cid=CID + 1)])]) as get:
                self.assertFalse(ui._fetch_sponsor_segments(BV, CID))
                get.assert_not_called()
                ui.sponsor_cfg['enabled'] = True
                out = ui._fetch_sponsor_segments(BV, CID)
                self.assertEqual(len(out), 1)
                self.assertEqual(out[0]['tier'], 'auto')
                self.assertTrue(out[0]['color'])


if __name__ == '__main__':
    unittest.main(verbosity=2)
