# Daily driver — offline endurance gate

Run from the repository root with Rust 1.96 and a populated Cargo cache:

```sh
CARGO_BUILD_JOBS=2 cargo test --offline --locked \
  --manifest-path crates/union-host-windows/Cargo.toml --bin union-desktop endurance_
apps/macos/package.sh check
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests -p test_verify_endurance.py
```

Observed on Apple Silicon: all three commands exited `0` (three Rust endurance
cases, the offline Mac launcher checks, and five synthetic report tests). The
broader `union-desktop` filters `controller:: session::tests` (15 tests), the
`union-core` filter `availability::` (four tests), and the touched Rust files'
format check also exited `0`.

The Rust gate advances eight virtual hours through the same receipt classifier,
foreground sharing policy and retry transition as the Windows launcher. It
exercises eight long idle waits and eight admitted sessions, with bursts of normal
pointer, key and scroll activity separated by quiet time. It checks clean
reconnects, short transport losses, sleep/wake, cancellation, exact lease and
retry deadlines, active and idle Stop, the eight-session bounded limit, capped
backoff, twelve successive admissions and terminal cleanup failures. It expects matched virtual
worker starts/exits, no old admission or focus scope reuse, and all 27 synthetic
key/button downs matched by ups, including held-key and drag losses. The
socket-free `union-net` filter `foreground_admission` checks the wait and
handshake deadlines separately. The first admitted session
consumes text, file, image and playback permission. The Mac check drives the
actual launcher receipt and reconnect logic on a virtual workday schedule. A
new confirmation starts with all optional sharing off; a canceled or stale
timer cannot present it.

These are offline simulations and synthetic launcher reports. No Windows host
or Mac viewer, network listener, native capture, codec, clipboard or input
injection runs. In particular, logical release and virtual resource balance do
not prove native process/handle cleanup, OS delivery, real sleep/wake, or
uninterrupted closed-lid operation for a workday.

## Analyze a later supervised pair

Use matched builds with foreground diagnostics enabled. Keep reports in a
private scratch folder. After **each** admitted attempt, copy `Windows Trial.txt`
(or the Windows local `Last Trial.txt`) and the Mac `Last Trial.txt` from
`~/Library/Application Support/Union/` before the next connection rotates them.
For an idle Stop, preserve the later Windows `Windows Listener.txt` separately.
Record which attempt the copies came from, whether the lid actually stayed
closed, which periods involved active work, and when any visible stall, drop,
sleep/wake, reconnect or Stop occurred. Use disposable content and approved
settings; do not capture raw desktop or clipboard data for this gate.

```sh
python3 scripts/verify_endurance.py "$WINDOWS_TRIAL" "$MAC_TRIAL"
# Optional: include the idle Stop report after that admitted trial.
python3 scripts/verify_endurance.py "$WINDOWS_TRIAL" "$MAC_TRIAL" --idle-stop "$WINDOWS_LISTENER"
```

- **Exit 0:** candidate pair with compatible ends and shutdown evidence. Reports
  have no shared run ID: check the operator's attempt notes before accepting the
  pair. The report checks a 30-second end-time tolerance, plausible durations,
  codec agreement and `enqueued <= published`. Enqueue and publication counts
  need not match. Do not substitute older files if either report is missing.
- **Exit 1:** unpaired, incomplete or unexpected shutdown evidence. Review the
  printed checks, including capture release balance, input release debt, and Mac
  decoder/window/endpoint teardown. A Windows-initiated active Stop can have an
  unclassified end even with both local shutdowns confirmed; use the operator's
  Stop observation rather than relabeling it a clean Mac disconnect. A clean idle
  Stop can legitimately return Windows process exit `1`: check the separate
  listener receipt, not the previously admitted report.
- **Exit 2:** unreadable or malformed input; check the selected files and build.
  Older Mac reports without the saved ending timestamp are incomplete, not
  evidence of a match. Output uses fixed labels and numeric diagnostics, not raw
  child errors, diagnostic details or profile information.

Mac inter-enqueue gaps include ordinary idle time. The enqueue tail measures
elapsed time since the last enqueue at the timing snapshot, not another completed
frame interval. Compare with Windows capture gaps (with and without quiet
refresh), encode, and local publish-write maxima. These aggregates have separate
monotonic clocks: they cannot locate the same stall across devices, identify its
cause, or establish that a frame was visible. Use the operator's timestamps and
active-versus-idle notes to investigate. The previously supervised closed-lid
baseline is separate; a full-workday hardware result on these builds remains
unverified.
