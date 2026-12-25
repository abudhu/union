"""Synthetic launcher reports; never open a real trial report in a test."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'verify_endurance.py'
START = 1_800_000_000_000
END = START + 8 * 60 * 60 * 1000


def host(*, listener=False):
    report = {
        'schema_version': 1, 'os': 'windows', 'mode': 'serve_control',
        'stop_reason': 'live_view_incomplete' if listener else 'desktop_disconnected',
        'shutdown': {'status': 'not_run' if listener else 'succeeded'},
        'cleanup_errors': [], 'capture_frames_received': 0 if listener else 901,
        'capture_frames_released': 0 if listener else 901,
        'live_view': {
            'until_disconnect': True, 'video_lane_opened': not listener,
            'viewer_closed_orderly': not listener, 'codec': 'h264',
            'frames_published': 0 if listener else 900,
            'input': {'inserted': 0 if listener else 20, 'cleanup_inserted': 0 if listener else 2,
                      'unresolved': 0, 'unconfirmed_releases': 0, 'desktop_pauses': 0},
            'timing': {'capture_gap': {'count': 900, 'max_us': 800_000},
                       'capture_gap_without_refresh': {'count': 899, 'max_us': 240_000},
                       'encode': {'count': 900, 'max_us': 41_000},
                       'publish': {'count': 900, 'max_us': 31_000}},
            'session': {'status': 'failed', 'detail': 'console interrupted paired control'},
        },
    }
    return report


def windows(report, start=START, end=END, code=0):
    return (f'build=0.3.0\r\nstarted_unix_ms={start}\r\nended_unix_ms={end}\r\n'
            f'{json.dumps(report, indent=2)}\nsurface_exit={code}\n')


def mac(end=END + 2000, notice='Clipboard off. Reconnect after Windows is waiting again.'):
    return (f'{notice}\nH.264 · 28790.0 s · 899 enqueued · 11 gaps over 250 ms · Max gap 11300.0 ms\n'
            'Viewer shutdown · Decoder joined yes · Window disposed yes · Decoder quiescent yes · Endpoint idle yes\n'
            f'Enqueue tail 610.0 ms\nended_unix_ms={end}\n')


class VerifyEnduranceTests(unittest.TestCase):
    def analyze(self, windows_text, mac_text, expected, *args, listener=None):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            (path / 'windows.txt').write_text(windows_text, encoding='utf-8')
            (path / 'mac.txt').write_text(mac_text, encoding='utf-8')
            command = [sys.executable, str(SCRIPT), 'windows.txt', 'mac.txt', *args]
            if listener is not None:
                (path / 'listener.txt').write_text(listener, encoding='utf-8')
                command += ['--idle-stop', 'listener.txt']
            result = subprocess.run(command, cwd=path, capture_output=True, text=True)
        self.assertEqual(result.returncode, expected, result.stderr + result.stdout)
        self.assertNotIn('private-example', result.stderr + result.stdout)
        return result.stdout + result.stderr

    def test_candidate_reports_stalls_without_assigning_cause_or_visibility(self):
        listener = windows(host(listener=True), END + 500, END + 3000, 1)
        output = self.analyze(windows(host()), mac(), 0, listener=listener)
        for item in ('Candidate pair', '900 published / 899 enqueued', '11 gaps over 250 ms', '11300.0 ms',
                     '610.0 ms', '800.0 ms', '240.0 ms', 'release debt=0', 'idle Stop verified',
                     'not visible-frame evidence', 'cannot attribute'):
            self.assertIn(item, output)

    def test_interruption_requires_both_typed_outcomes_and_cleanup(self):
        report = host()
        report['stop_reason'] = 'desktop_retryable_boundary'
        report['live_view'].update(desktop_boundary='transport_timeout', viewer_closed_orderly=False)
        notice = 'The network connection was lost. Reconnect with fresh approval when Windows is waiting again.'
        output = self.analyze(windows(report, code=1), mac(notice=notice), 0)
        self.assertIn('verified transport interruption', output)
        self.assertIn('end outcomes do not agree', self.analyze(windows(report, code=1), mac(), 1))
        report['live_view']['desktop_boundary'] = 'system_resumed'
        self.assertIn('verified Windows resume boundary', self.analyze(windows(report, code=1), mac(notice=notice), 0))
        report['live_view']['input']['unconfirmed_releases'] = 1
        self.assertIn('release debt=1', self.analyze(windows(report, code=1), mac(notice=notice), 1))
        report['live_view']['input']['unconfirmed_releases'] = 0
        report['live_view']['input']['unresolved'] = 1
        report['cleanup_errors'] = ['private-example']
        output = self.analyze(windows(report, code=1), mac(notice=notice), 1)
        self.assertIn('release debt=1', output)
        self.assertIn('cleanup errors=1', output)

    def test_stale_mismatched_and_incomplete_evidence(self):
        for text, diagnostic in (
            (mac(END + 30_001), 'end times too far apart'),
            (mac().replace('28790.0 s', '29999.0 s'), 'duration does not fit'),
            (mac().replace('899 enqueued', '901 enqueued'), 'enqueued exceeds published'),
            (mac().replace('H.264', 'HEVC Main'), 'codecs differ'),
            (mac().replace('Endpoint idle yes', 'Endpoint idle unreported'), 'Mac shutdown unconfirmed'),
            (mac().split('ended_unix_ms=')[0], 'Mac ended_unix_ms missing'),
            (mac().replace('11 gaps', '900 gaps'), 'Mac gap count exceeds intervals'),
        ):
            with self.subTest(diagnostic=diagnostic):
                self.assertIn(diagnostic, self.analyze(windows(host()), text, 1))
        self.assertIn('wall-clock end difference 30000 ms', self.analyze(windows(host()), mac(END + 30_000), 0))
        self.assertIn('malformed Windows trial', self.analyze('private-example', mac(), 2))
        invalid = host()
        invalid['live_view']['input']['unresolved'] = False
        self.assertIn('unresolved', self.analyze(windows(invalid), mac(), 2))

    def test_active_stop_and_capture_imbalance_are_not_clean_disconnects(self):
        report = host()
        report['stop_reason'] = 'live_view_incomplete'
        report['live_view']['viewer_closed_orderly'] = False
        output = self.analyze(windows(report, code=1), mac(notice='The control channel failed.'), 1)
        self.assertIn('Windows exit=1 (unclassified end); shutdown confirmed', output)
        report['capture_frames_released'] -= 1
        output = self.analyze(windows(report, code=1), mac(notice='The control channel failed.'), 1)
        self.assertIn('capture releases=900/901', output)
        self.assertIn('Windows shutdown unconfirmed', output)

    def test_idle_listener_must_be_newer_and_not_an_admitted_trial(self):
        stale = windows(host(listener=True), START - 2000, START - 1000, 1)
        self.assertIn('predates', self.analyze(windows(host()), mac(), 1, listener=stale))
        admitted = windows(host(), END, END + 3000, 0)
        self.assertIn('idle Stop not verified', self.analyze(windows(host()), mac(), 1, listener=admitted))


if __name__ == '__main__':
    unittest.main()
