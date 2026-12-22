#!/usr/bin/env python3
"""Analyze non-work camera observations for the desktop latency gate."""

import argparse
import csv
from fractions import Fraction
import hashlib
import io
from pathlib import Path
import re

HEADER = ['trial', 'input_frame', 'visible_frame']
MIN_SAMPLES = 100
TARGET_MS = 75


def observations(data):
    rows = csv.reader(io.StringIO(data.decode('utf-8-sig'), newline=''), strict=True)
    header = next(rows, None)
    if header not in (HEADER, HEADER + ['source_frame']):
        raise ValueError('expected trial,input_frame,visible_frame[,source_frame]')
    trials = set()
    inputs = set()
    visible_delays = []
    source_delays = []
    presentation_delays = []
    for row in rows:
        if len(row) != len(header) or not all(re.fullmatch('[0-9]+', v) for v in row):
            raise ValueError(f'line {rows.line_num}: expected {len(header)} unsigned integers')
        trial, start, visible, *source = map(int, row)
        if trial in trials or start in inputs:
            raise ValueError(f'line {rows.line_num}: duplicate trial or input frame')
        trials.add(trial)
        inputs.add(start)
        if visible < start or (source and not start <= source[0] <= visible):
            raise ValueError(f'line {rows.line_num}: reversed frame order')
        visible_delays.append(visible - start)
        if source:
            source_delays.append(source[0] - start)
            presentation_delays.append(visible - source[0])
    if not visible_delays:
        raise ValueError('no observations')
    return visible_delays, source_delays, presentation_delays


def summarize(label, frames, ms_per_frame):
    frames.sort()

    def percentile(p):
        rank = (p * len(frames) + 99) // 100
        return frames[rank - 1] * ms_per_frame

    def display(ms):
        whole, fraction = divmod(round(ms * 1000), 1000)
        return f'{whole}.{fraction:03d}'

    p95 = percentile(95)
    return p95, (f'{label}_ms p50={display(percentile(50))} p95={display(p95)} '
                 f'max={display(frames[-1] * ms_per_frame)}')


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog='''Example: python3 scripts/verify_latency.py observations.csv --fps 240

Use one constant-rate high-speed recording of synthetic, non-work content.
UTF-8 CSV, exact header (choose one for the entire file):
  trial,input_frame,visible_frame
  trial,input_frame,visible_frame,source_frame
One interaction per row; all values are nonnegative decimal integers.
Trial numbers and physical input frame indices must each be unique.
Record physical input <= optional Windows source result <= Mac visible result
as frame indices from that same recording, never separate device clocks.

Milliseconds = frame difference * 1000 / fps. Nearest rank p uses sorted
position ceil(p * count / 100), starting at 1. Display rounded to 0.001 ms;
only unrounded input-to-Mac p95 determines the latency threshold.
Exit 0: >=100 samples and p95 <=75 ms. Exit 1: insufficient samples or
threshold exceeded. Exit 2: invalid arguments, unreadable or invalid CSV.
Keep the raw CSV SHA-256 with the report for release evidence.''')
    parser.add_argument('csv', type=Path, help='camera observations CSV')
    parser.add_argument('--fps', required=True, help='positive camera capture rate in frames/sec (decimal)')
    args = parser.parse_args()
    try:
        if not re.fullmatch(r'[0-9]+(?:\.[0-9]+)?', args.fps) or not (fps := Fraction(args.fps)):
            raise ValueError('--fps must be a positive decimal')
        data = args.csv.read_bytes()
        visible, source, presentation = observations(data)
        ms_per_frame = 1000 / fps
        p95, summary = summarize('input_to_visible', visible, ms_per_frame)
        lines = [summary]
        if source:
            lines.append(summarize('input_to_source', source, ms_per_frame)[1])
            lines.append(summarize('source_to_visible', presentation, ms_per_frame)[1])
    except (OSError, ValueError, csv.Error) as error:
        parser.error(str(error))

    print(f'csv_sha256={hashlib.sha256(data).hexdigest()}')
    print(f'samples={len(visible)} fps={args.fps}')
    print(*lines, sep='\n')
    if len(visible) < MIN_SAMPLES:
        print(f'INSUFFICIENT: need at least {MIN_SAMPLES} samples')
        return 1
    if p95 > TARGET_MS:
        print(f'FAIL: unrounded p95 exceeds {TARGET_MS} ms')
        return 1
    print(f'PASS: p95 <= {TARGET_MS} ms')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
