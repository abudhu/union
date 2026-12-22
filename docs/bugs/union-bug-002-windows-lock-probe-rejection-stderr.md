# UNION-BUG-002: Standalone Windows lock probe can block reporting rejected stdout

**Status:** Open, deferred. **Scope:** Dev-only `windows-lifecycle` example. **Impact:** Not a blocker for B5 host integration while this example stays out of the run path. It does not affect the shipping host CLI or `--connect-view`.

## Failure condition

On Windows ARM64, if a launcher routes stdout and stderr to the same unsupported pipe, the probe rejects stdout before creating a window, then writes a message to unchecked stderr. If the pipe cannot accept the write, that synchronous write can block before the process returns failure. Ignoring the write result does not avoid the I/O. The failure should return a nonzero exit without writing to an unvalidated stream or entering window setup.

This is a source and target-codegen review finding, not a reproduced native hang. The synchronous regular-file success path passed that part of review; the standalone candidate failed the overall spec gate and was neither transferred nor run on Windows.

- Source: [`crates/union-host-windows/examples/windows-lifecycle.rs:605–610`](../../crates/union-host-windows/examples/windows-lifecycle.rs#L605), candidate SHA-256 `c30e0e38f55fa9514f196967c6150ed91966c62848c45309c49cff8a7ec69d31`.
- Evidence: `deleg_33c38662`; local build and test receipt `target/probes/phase-b5-windows-lock-probe-file-output-parent-gates.json`, SHA-256 `4a5eb7e70b7df6ae8b0707cf70463b288c581e8c4e3a8152d77baf8103e7f837`. The 19 passing local tests did not exercise this native rejection-path write.

## Revisit only if the standalone probe is needed again

1. Remove the unchecked rejection write, or report failure only through a separately validated nonblocking path. Test that rejected stdout causes no output attempts and no native setup.
2. Rebuild and independently review the exact candidate before any Windows run. If native reproduction is useful, use a separately approved supervised fixture with a whole-process deadline.

The B5 host still needs native proof that a Windows lock stops the exact session and that teardown completes with input forwarding disabled. Deferring this diagnostic does not waive that requirement or authorize any device action.
