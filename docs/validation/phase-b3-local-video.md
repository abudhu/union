# B3 native video validation

## Local smoke tests

**Passed on each device separately.** These were two independent authenticated localhost sessions with synthetic video, not a paired Surface-to-Mac session. No desktop capture, LAN listener, or managed-device settings change was used.

| Device and command | Observed result |
| --- | --- |
| Windows ARM64 Surface: `.\union-host-b3-r2.exe --synthetic-video-loopback --json` | User ran the probe and reported exit `0` in 366 ms. The async Qualcomm H.264 hardware MFT encoded three generated 1920×1080 frames. The localhost receiver admitted all three ordered AVCC access units (82,167 bytes, matching the encoder). Encoder drain, EOF, joined shutdown and cleanup passed. No decode or presentation. |
| Apple Silicon Mac, from repo root: `target/phase-b3-mac-appkit-parent/debug/union-client-macos --probe-stream-window --json` | Parent ran the probe under a 20-second subprocess watchdog; exit `0` after 3.38 s. Required hardware decode was verified: 90 submitted, decoded, and enqueued, 90 retains and releases, zero replaced images or reported renderer backpressure. Clean EOF, decoder/host joins, idle endpoints and quiescent shutdown. **Amit confirmed the clip played and the window closed on its own.** |

## Provenance

- Surface executable SHA-256: `b839d3e703f598562c5495d50aaac13d9b8e92751e9f8d56e2938578eba3fbf6`. Build/inspection receipt: `target/probes/phase-b3-windows-r2-parent-gates.json`. User-reported run: `target/probes/surface-smoke/surface-b3-r2-receipt.json`.
- Mac executable SHA-256: `1cd0d19d33a2f7dfc570861a02240246fcbcc0b8e439263ba1b2c8db461dd2b9`. The pinned 640×360 `LOCAL_MAC_SYNTHETIC` clip SHA-256: `160dbb9bf35e0e2e04d9e6cf37c5ff78a12df425321d1734cab651e1406e2e7b`. Reviewed artifact, fixture, and source fingerprints were checked before and after the run. Raw result and separate operator observation: `target/probes/phase-b3-mac-window-smoke-v1.json`.
- The Mac renderer returned a non-null displayed buffer in 521 polls. Those polls and the 90 enqueues are not distinct displayed-frame counts or photon timing. Neither total probe duration is a latency measurement. The Mac video bridge remains the SDK-compiled Objective-C prototype, not an `objc2` migration.

## Paired pipeline live view

**Passed one authorized view-only minute.** The Surface captured monitor 0 at 2496×1664 for 60.000632 seconds. Both endpoints exited `0`. Amit reported “WAY Better”. This is the playback baseline for subsequent interaction tests.

| Gate | Paired result |
| --- | --- |
| Surface | 1,666 WGC frames acquired, copied and released; 1,666 conversions, Qualcomm hardware H.264 inputs, validated outputs and publications. No unsubmitted drops, source-time rejects or restart. |
| Rate | 27.77 publications/s and 7.67 Mbit/s of encoded payload on average over the capture interval. Neither is a screen refresh or network traffic measurement. |
| Mac | 1,666 received, submitted, hardware-decoded and enqueued. No software fallback, replacements, renderer backpressure, callback errors or overflow. All 1,666 retained images released. |
| Finish | Host drain, acknowledged FIN, typed EOF, matching terminal receipt, decoder invalidation and quiescence, window disposal and endpoint idle all reported successful. |
| HEVC | Windows enumerated one hardware NV12 → HEVC encoder candidate. The trial did not activate it, encode HEVC or test Mac HEVC interoperability. |

Windows SHA-256 `6018024f9153bb25f4baf961d6fab4253de12d68946757803bc9e641e9002d24`; Mac `d8383f7f90a99b888b0f0bfd8cb770196a0dad17e2498f97e8f81ed82ce92a8e`. Local operator evidence: `target/probes/phase-b3-successor-timeout/pipeline.dyFtPOM0/held-pair/placement/operator-output.txt` (SHA-256 `abbb390e493352e4bb8121397848a876e66b987e17fbbec8df82ec8dcd912693`).

## Paired v9-r2 live view

**Passed the scoped 60-second paired view-only trial.** In one explicitly authorized LAN run, the selected lid-open Surface display (monitor 0, 2496×1664) was captured for **60.000364 seconds**. Windows and macOS both exited `0`. Amit confirmed the stopwatch kept moving on the Mac throughout.

| Gate | Paired result |
| --- | --- |
| Capture, encode and transport | 173 WGC frames acquired/copied/released and 173 valid H.264 frames encoded by the Qualcomm hardware MFT and published. CameraRecord verified; no source-time rejects or unsubmitted drops. |
| Apple Silicon decode and enqueue | 173 received, hardware-decoded and enqueued, no software fallback, renderer backpressure, replacements, or callback queue overflow. That is about 2.88 published frames/s over the measured run, not a display cadence measurement. |
| Orderly finish | Encoder drained; QUIC video FIN acknowledged; Mac observed typed EOF and the authenticated host terminal receipt with matching duration and frame count. Decoder invalidated and joined, retained/released images balanced, window disposed, both endpoints idle. |

Reviewed artifact SHA-256: Windows `f5d9298942c714e40889e5fb3ecab3ac82d68d0ea5f21b4c1d1e15f6aff3c04e`; Mac `7e870452ddccae43b2f58d27da88478c6101ab00438474a3dd6baf1639a4253f`. Build receipt: `target/probes/phase-b3-live-recovery-integrated-parent-gates-r2.json`. Operator-pasted reports and exit codes: `target/probes/live-view-trial-v9-r2/paired-v9-r2-full-minute.json` (SHA-256 `c29ceb7a074e5b7c9578047ac19d7e765f734eb12638f87ecb94406caa70b200`).

Separate operator observation: “Stop watch was moving the whole time.” Saved in `target/probes/live-view-trial-v9-r2/paired-v9-r2-operator-observation.json` (local evidence, SHA-256 `d40197d4e67a0bea325afc9b172a7b8065a69ea3191b391cfe2e10300431c4f3`). Window disposal and orderly close come from the endpoint reports, not a separate statement that the operator saw the window close.

## Still open

Neither minute measured distinct displayed frames or input-to-visible-response latency. Neither exercised a video-generation restart, isolated the earlier publish-stall cause, or established sustained closed-lid operation or performance alongside a call. Any future live capture, non-loopback or managed-device trial still requires its own opt-in.
