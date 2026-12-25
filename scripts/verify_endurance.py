#!/usr/bin/env python3
"""Compare explicitly selected Union launcher reports locally; print no raw log text."""

import argparse
from decimal import Decimal
import json
from pathlib import Path
import re

MAX_REPORT = 2 * 1024 * 1024
# Completion timestamps are independent wall clocks, not latency measurements.
END_SKEW_MS = 30_000
UINT = r'[0-9]{1,20}'
MS = rf'(?:<0\.1|{UINT}\.[0-9])'
SHUTDOWN_FIELDS = ('Decoder joined', 'Window disposed', 'Decoder quiescent', 'Endpoint idle')
MAC_CLEAN = 'Clipboard off. Reconnect after Windows is waiting again.'
MAC_INTERRUPTED = 'The network connection was lost. Reconnect with fresh approval when Windows is waiting again.'


def load(path, label):
    try:
        with path.open('rb') as file:
            data = file.read(MAX_REPORT + 1)
        if len(data) <= MAX_REPORT:
            return data.decode('utf-8-sig').replace('\r\n', '\n')
    except (OSError, UnicodeError):
        raise ValueError(f'cannot read {label} as UTF-8') from None
    raise ValueError(f'{label} exceeds 2 MiB')


def fields(data, *path):
    for key in path:
        if not isinstance(data, dict):
            return None
        data = data.get(key)
    return data


def uint(data, *path, optional=False):
    value = fields(data, *path)
    if optional and value is None:
        return None
    if type(value) is not int or not 0 <= value < 2**64:
        raise ValueError(f"missing or invalid Windows {'.'.join(path)}")
    return value


def unique_object(items):
    result = dict(items)
    if len(result) != len(items):
        raise ValueError('duplicate JSON field')
    return result


def windows(text, label):
    envelope = re.fullmatch(
        rf'build=[^\n]+\nstarted_unix_ms=({UINT})\nended_unix_ms=({UINT})\n'
        r'(\{.*\})\s*\nsurface_exit=(-?[0-9]{1,10})\s*', text, re.DOTALL,
    )
    if envelope:
        start, end, body, code = envelope.groups()
        try:
            data = json.loads(body, object_pairs_hook=unique_object)
        except (ValueError, RecursionError):
            data = None
        if (int(start) <= int(end) and type(fields(data, 'schema_version')) is int
                and data['schema_version'] == 1 and data.get('os') == 'windows'
                and data.get('mode') == 'serve_control'
                and fields(data, 'live_view', 'until_disconnect') is True):
            return int(start), int(end), int(code), data
    raise ValueError(f'malformed {label}; expected the launcher envelope and foreground serve_control JSON')


def one(lines, pattern, label):
    matches = [match for line in lines if (match := re.fullmatch(pattern, line))]
    if len(matches) > 1:
        raise ValueError(f'duplicate Mac {label}')
    return matches[0] if matches else None


def mac(text):
    lines = text.splitlines()
    if not lines:
        raise ValueError('empty Mac launcher report')
    end = one(lines, rf'ended_unix_ms=({UINT})', 'ended_unix_ms')
    session = one(lines, rf'(H\.264|HEVC Main) · ({UINT}\.[0-9]) s · ({UINT}) enqueued'
                  rf'(?: · ({UINT}) gaps over 250 ms)?(?: · Max gap ({MS}) ms)?', 'session summary')
    detail = one(lines, 'Viewer shutdown' + ''.join(
        f' · {field} (yes|no|unreported)' for field in SHUTDOWN_FIELDS), 'shutdown summary')
    tail = one(lines, rf'Enqueue tail ({MS}) ms', 'enqueue tail')
    codec, elapsed, count, gaps, peak = session.groups() if session else (None,) * 5
    return (lines[0], int(end[1]) if end else None, codec, Decimal(elapsed) if elapsed else None,
            int(count) if count else None, int(gaps) if gaps else None, peak,
            detail.groups() if detail else ('unreported',) * 4, tail[1] if tail else None)


def cleanup(report):
    errors = fields(report, 'cleanup_errors')
    if not isinstance(errors, list):
        raise ValueError('missing or invalid Windows cleanup_errors')
    received = uint(report, 'capture_frames_received')
    released = uint(report, 'capture_frames_released')
    debt = (uint(report, 'live_view', 'input', 'unresolved')
            + uint(report, 'live_view', 'input', 'unconfirmed_releases'))
    return received, released, debt, len(errors)


def max_ms(live, stage):
    count = uint(live, 'timing', stage, 'count', optional=True)
    peak = uint(live, 'timing', stage, 'max_us', optional=True)
    if not count or peak is None:
        return 'unreported'
    return f'{Decimal(peak) / 1000:.1f} ms'


def analyze(host, viewer, listener):
    start, end, code, report = host
    live = report['live_view']
    published = uint(live, 'frames_published')
    received, released, debt, errors = cleanup(report)
    cleanup_ups = uint(live, 'input', 'cleanup_inserted', optional=True)
    windows_ok = (fields(report, 'shutdown', 'status') == 'succeeded' and debt == errors == 0
                  and received == released)
    reason = fields(report, 'stop_reason')
    if (code == 0 and reason == 'desktop_disconnected' and live.get('viewer_closed_orderly') is True):
        outcome = 'clean disconnect'
    elif (code == 1 and reason == 'desktop_retryable_boundary' and live.get('viewer_closed_orderly') is False
          and live.get('desktop_boundary') == 'transport_timeout'):
        outcome = 'transport interruption'
    elif (code == 1 and reason == 'desktop_retryable_boundary' and live.get('viewer_closed_orderly') is False
          and live.get('desktop_boundary') == 'system_resumed'):
        outcome = 'Windows resume boundary'
    else:
        outcome = 'unclassified end'

    notice, mac_end, mac_codec, elapsed, enqueued, gaps, peak, mac_shutdown, tail = viewer
    mac_outcomes = {MAC_CLEAN: ('clean disconnect',),
                    MAC_INTERRUPTED: ('transport interruption', 'Windows resume boundary')}.get(notice, ())
    pairing = []
    issues = []
    if mac_end is None:
        pairing.append('Mac ended_unix_ms missing; use a report from this build, not a prior trial')
    elif abs(mac_end - end) > END_SKEW_MS:
        pairing.append('end times too far apart; check both device clocks and report rotation')
    elif elapsed is not None and (mac_end < start or mac_end - elapsed * 1000 < start - END_SKEW_MS):
        pairing.append('Mac session duration does not fit the Windows listener window')
    if not enqueued or not published:
        pairing.append('both endpoints must report pictures for candidate pairing')
    elif enqueued > published:
        pairing.append('Mac enqueued exceeds published on Windows; check that the reports match')
    if mac_codec and {'H.264': 'h264', 'HEVC Main': 'hevc'}[mac_codec] != live.get('codec'):
        pairing.append('codecs differ; choose the same session on both devices')
    if enqueued and gaps is not None and gaps >= enqueued:
        issues.append('Mac gap count exceeds intervals')
    if enqueued and enqueued > 1 and (gaps is None or peak is None):
        issues.append('Mac enqueue interval evidence incomplete')
    if not windows_ok:
        issues.append('Windows shutdown unconfirmed; inspect local cleanup evidence and check keyboard/buttons')
    if any(field != 'yes' for field in mac_shutdown):
        issues.append('Mac shutdown unconfirmed; verify decoder, window, and endpoint before retrying')
    if outcome not in mac_outcomes:
        issues.append('end outcomes do not agree or are unclassified; check operator notes before reconnecting')
    if uint(live, 'input', 'desktop_pauses') != 0:
        issues.append('Windows desktop changed; this run does not qualify as ordinary reconnect evidence')

    def value(number):
        return 'unreported' if number is None else str(number)

    wall_delta = f'{abs(mac_end - end)} ms' if mac_end is not None else 'unreported'
    lines = [
        'Candidate pair (operator must confirm; no shared report ID)' if not pairing else 'Pair not established',
        f'Windows listener lifetime {Decimal(end - start) / 1000:.1f} s; Mac admitted duration '
        f'{elapsed if elapsed is not None else "unreported"} s; wall-clock end difference {wall_delta}',
        f'Frames: {published} published / {value(enqueued)} enqueued (not visible-frame evidence)',
        f'Mac stalls: {value(gaps)} gaps over 250 ms; max {peak + " ms" if peak else "unreported"}; '
        f'enqueue tail {tail + " ms" if tail else "unreported"}',
        f'Windows stage maxima: capture gap {max_ms(live, "capture_gap")}; '
        f'without refresh {max_ms(live, "capture_gap_without_refresh")}; '
        f'encode {max_ms(live, "encode")}; publish write {max_ms(live, "publish")}',
        'Gaps include idle time; independent aggregates cannot attribute the same stall across devices.',
        f'Windows exit={code} ({outcome}); shutdown {"confirmed" if windows_ok else "unconfirmed"}; '
        f'capture releases={released}/{received}; '
        f'cleanup ups={value(cleanup_ups)}; release debt={debt}; cleanup errors={errors}',
        'Mac shutdown: ' + '; '.join(f'{key} {field}' for key, field in zip(SHUTDOWN_FIELDS, mac_shutdown)),
    ]
    if listener:
        idle_start, idle_end, idle_code, idle = listener
        idle_live = idle['live_view']
        if idle_start < end or idle_end <= end:
            issues.append('Windows listener report predates or overlaps the admitted trial; select the later idle Stop')
        elif (idle_code == 1 and idle.get('stop_reason') == 'live_view_incomplete'
              and fields(idle, 'shutdown', 'status') == 'not_run' and cleanup(idle) == (0, 0, 0, 0)
              and idle_live.get('video_lane_opened') is False and uint(idle_live, 'frames_published') == 0
              and uint(idle_live, 'input', 'inserted') == 0 and uint(idle_live, 'input', 'cleanup_inserted') == 0
              and fields(idle_live, 'session', 'status') == 'failed'
              and fields(idle_live, 'session', 'detail') == 'console interrupted paired control'):
            lines.append('Windows idle Stop verified (exit=1; no media or input; operator must confirm Stop)')
        else:
            issues.append('Windows idle Stop not verified; expected a reaped listener with no media or input')

    lines.extend(f'CHECK: {issue}' for issue in pairing + issues)
    if not pairing and not issues:
        lines.append(f'PASS: candidate pair with verified {outcome} teardown; not a hardware endurance verdict')
    return lines, int(bool(pairing or issues))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('windows', type=Path, help='Windows Trial.txt from the reviewed attempt')
    parser.add_argument('mac', type=Path, help='Mac Last Trial.txt from the same attempt')
    parser.add_argument('--idle-stop', type=Path, help='optional Windows Listener.txt from the later Stop')
    args = parser.parse_args()
    try:
        host = windows(load(args.windows, 'Windows trial'), 'Windows trial')
        viewer = mac(load(args.mac, 'Mac trial'))
        listener = (windows(load(args.idle_stop, 'Windows listener'), 'Windows listener')
                    if args.idle_stop else None)
        lines, status = analyze(host, viewer, listener)
    except ValueError as error:
        parser.exit(2, f'error: {error}\n')
    print('\n'.join(lines))
    return status


if __name__ == '__main__':
    raise SystemExit(main())
