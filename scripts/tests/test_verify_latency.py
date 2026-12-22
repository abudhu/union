"""Synthetic frame observations only; not release measurements."""

import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'verify_latency.py'
HEADER = 'trial,input_frame,visible_frame'


def observations(delays):
    return HEADER + '\r\n' + ''.join(
        f'{i},{100*i},{100*i+d}\r\n' for i, d in enumerate(delays, 1)
    )


class VerifyLatencyTests(unittest.TestCase):
    def analyze(self, data, expected, fps='240'):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'frames.csv'
            path.write_bytes(data.encode())
            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(path), '--fps', fps],
                capture_output=True, text=True,
            )
        self.assertEqual(result.returncode, expected, result.stderr or result.stdout)
        if expected == 2:
            self.assertIn('error:', result.stderr)
            self.assertFalse(result.stdout)
        return result.stdout

    def test_nearest_rank_inclusive_boundary_and_raw_hash(self):
        data = observations([24]*5 + [18]*45 + [12]*50)
        report = self.analyze(data, 0)
        for field in ('samples=100', 'p50=50.000', 'p95=75.000', 'max=100.000',
                      'PASS', hashlib.sha256(data.encode()).hexdigest()):
            self.assertIn(field, report)
        self.assertIn('FAIL', self.analyze(data, 1, '239.99999999999999999'))
        self.assertIn('p95=100.000', self.analyze(observations([24]*6 + [18]*94), 1))

    def test_short_and_source(self):
        self.assertIn('INSUFFICIENT', self.analyze(observations([0]*99), 1))
        report = self.analyze(HEADER + ',source_frame\n1,1,19,7\n', 1)
        self.assertIn('input_to_visible_ms p50=75.000', report)
        self.assertIn('source_to_visible_ms p50=50.000', report)
        self.assertIn('input_to_source_ms p50=25.000', report)

    def test_invalid(self):
        for data in ('', HEADER, 'a,b,c\n1,2,3', HEADER + ',source_frame\n1,2,4,5',
                     HEADER + ',source_frame\n1,2,4,1', HEADER + ',source_frame\n1,2,4,',
                     *(HEADER + '\n' + row for row in (
                         '1,-1,2', '1,2,1', '1,1.0,2', '1,2', '1,2,3,4', '1,2,3\n\n',
                         '1,2,3\n1,4,5', '1,2,3\n2,2,3', '1,2,"3', ',1,2'))):
            with self.subTest(data=data):
                self.analyze(data, 2)
        for fps in ('0', '-1', 'nan', 'inf', '240/0'):
            with self.subTest(fps=fps):
                self.analyze(observations([1]), 2, fps)
