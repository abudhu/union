# UNION-BUG-001: Hover exit can incorrectly permit automatic focus return

**Status:** Fixed in the B5 focus pump, verified offline. **Scope:** macOS hover-to-control and previous-app restoration. Live foreground restoration and enabling hover in a paired session remain gated.

## Reproduction

A no-window Objective-C test on the unapproved focus/pointer split staged a pointer move, dispatched a normal tracking exit, and made the first post-dispatch `pointerInside` read report an intervening reentry. Later reads were outside again; ownership and observer epoch were unchanged. The pump discarded the point but returned a clean leave (`flags=13`, `epoch=1`) because it ignored the earlier inside read. A caller could consequently consider automatic app restoration after ordered lease cleanup, even though the observed reentry should veto that effect. This is a deterministic harness result, not a live macOS incident. The B5 motion path has no runtime caller; the existing B4 probe was not changed by this deferral.

- Source: `crates/union-client-macos/native/probe.m:995` in frozen manifest `61fc9946f9c0773c765008b44cbccc59826419c4b330f1127b4f4c87cce21c50`.
- Evidence: `target/probes/phase-b5-focus-pointer-split-review-reproduction-r1.json`, SHA-256 `d6bb9b780d35135f0135e5d92b0a9b754d2639a8452d6082a54a2a9646ebd7d8`. Clang exit `0`; harness exit `1`; row `kind=0` records one inside witness, false clean leave, and no point. The receipt also records two click-to-control findings: observed ownership loss swallowed by pause classification, and a point surviving a layout-only change during terminal cleanup.

## Offline regression

The B5 pump now treats an observed reentry as a veto for the rest of the handoff, even if the pointer is outside again before cleanup. The veto survives the event and terminal pool drains and a later attempt to return focus. An ownership loss during pause classification vetoes the handoff even when the key is dispatched normally. A layout-only change discards stale motion without revoking focus. The B4 pump is unchanged.

The no-window `native_exception_cleanup` test exercises B5 hover without motion sampling and click-only motion with a staged point. It covers the first read after exit, reentry followed by another dispatch outside, both cleanup boundaries, ownership loss, observer advance, and pressed buttons. Only the clean exit permits a request to the prior-app double. The test does not prove actual foreground focus, lease ordering, or live pointer behavior.

Network-denied regression: `cargo test --locked --offline --manifest-path crates/union-client-macos/Cargo.toml --test native_exception_cleanup -- --exact native_exception_cleanup --nocapture` failed before the fix (exit 101; false clean leave `flags=13`) and passed afterward (exit 0; transient reentry `flags=29`, clean leave `flags=13`, zero UI windows).

## Acceptance before enabling hover return

1. An observed reentry, focus or episode change, native drag, close, pause, or uncertainty retires the handoff's restore eligibility. A later matching observation cannot clear it. Exercise the actual dispatch and native cleanup boundaries without a window or sockets first.
2. A genuine clean exit stops forwarding, orders release before any restore request, and only considers restoring the exact prior app if the local episode is still current and no newer user focus choice intervened. Do not equate an accepted activation request with foreground focus.
3. After independent review and separate opt-in, verify on the real Mac that the correct prior app comes foreground without a click and before the test window closes. Do not enable hover in the existing view-only path.
