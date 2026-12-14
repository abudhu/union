# Union protocol v1 — Phase A portable contract

Status: framing, a small closed control vocabulary, pointer geometry and input
lease decisions are implemented in `union-core`. This is not a running remote
desktop, transport, pairing implementation or complete B/C protocol. All core
APIs are synchronous decisions over caller-owned data; none perform I/O.

## Fixed frame header

Exactly 24 bytes, all integers **big-endian**:

| Offset | Width | Field |
| --- | --- | --- |
| 0 | 2 | version, exactly 1 |
| 2 | 2 | kind: Control=1, Video=2, File=3, Audio=4 |
| 4 | 8 | generation |
| 12 | 8 | sequence |
| 20 | 4 | payload length, excluding this header |

Read exactly the fixed header into stack storage, call `Header::decode`, check
expected stream kind/generation/order, then and only then obtain bounded payload
storage. The parser rejects both short and long header slices, unsupported
versions, unknown kinds, zero length and lengths above these inclusive caps:

- Control, File, Audio: 65,536 bytes.
- Video: 4,194,304 bytes per access unit/config message.

**Zero-length frames are forbidden for every kind.** A control operation has at
least its enum tag; empty media/file chunks are not keepalives or EOF markers.
Transport EOF and future explicit transfer completion messages are distinct.
`Header::new`, `validate` and `encode` all check send-side invariants; public
fields are not a bypass. No parser allocates from a claimed wire length.

Example golden header (Video, generation `0x0102030405060708`, sequence
`0x1112131415161718`, payload length `0x00010203`):

```text
00 01 00 02 01 02 03 04 05 06 07 08 11 12 13 14 15 16 17 18 00 01 02 03
```

## Control body: bounded postcard subset

Use `encode_control` / `decode_control`, not unchecked direct deserialization.
Current control bodies have an additional **64-byte** cap, checked before
postcard decoding; storage can therefore be a fixed stack array. This is a
stricter subset of the general 64 KiB control framing limit. `Control` has no
`Vec`, string, map, byte buffer or recursive field, and serde/postcard default
allocation features are disabled. Claimed collection lengths cannot cause an
allocation: the schema has no such lengths. Unknown tags, malformed/truncated
varints, invalid booleans/button tags, excess size and any trailing bytes fail.
Semantic validation is applied on both send and receive. The decoder also
revalidates kind, header version/length limits and exact body/header length.

Postcard enum tags and unsigned integers use its varint representation; signed
pointer integers use its signed representation (zigzag varints). Arrays are
fixed-width with no length prefix. The following variant and field order is
part of v1 and must not silently change:

| Tag | Variant | Fields in serialization order |
| --- | --- | --- |
| 0 | Hello | version:u16, capabilities:u32 |
| 1 | Heartbeat | session:[u8;16], lease_id:u64 |
| 2 | Acquire | session:[u8;16], request_id:u64 |
| 3 | AcquireAck | session:[u8;16], request_id:u64, lease_id:u64 |
| 4 | Release | session:[u8;16], lease_id:u64 |
| 5 | Key | session:[u8;16], lease_id:u64, key:{scan:u16, extended:bool}, pressed:bool |
| 6 | Button | session:[u8;16], lease_id:u64, button, pressed:bool |
| 7 | Pointer | session:[u8;16], lease_id:u64, x:i32, y:i32 |
| 8 | Pause | session:[u8;16] |

Button tags: Left=0, Right=1, Middle=2, X1=3, X2=4. Capability bits:
video=1, input=2; zero is allowed, other bits are rejected in this subset.
Hello must advertise version 1. Session IDs must not be all zero; lease/request
IDs in control bodies must be nonzero. Core validates their shape, **not their
authority**. Future authenticated transport must issue an unpredictable session
ID and validate exact session identity, negotiated permissions, direction,
display/input generation, acquire-request state and lease ID before dispatch.
Session provisioning and full Hello/connection state are deliberately deferred;
this enum alone is not a complete connection handshake.

Hello `{version:1, capabilities:3}` is `00 01 03`. Pause is tag `08` followed
by exactly 16 session bytes. Golden header/Hello/Pause/Key tests pin the layout.

## Sequence and generation ownership

`SendSequence::new(0)` starts at zero; `reserve` consumes a number even if a send
subsequently fails. `u64::MAX` can be used once; all further reservations fail
with `SequenceExhausted`, never wrap. End that generation/session rather than
reuse an identifier. Future host lease/request/generation allocators must also
use checked monotonic assignment and retire the session on exhaustion.

Create `ReceiveOrder` with the **locally expected** kind and generation, not
values adopted from an untrusted header. `accept` revalidates the header,
requires exact kind/generation, and strictly increasing sequences (gaps are
allowed; repeats, regressions and wraparound are not). It rejects stale/future
generations before dispatch and does not advance on rejection. Call it before
reading/dispatching a body; a subsequent malformed body ends the stream, not a
reset of sequence history. Create a fresh validator only after an authorized
generation transition. Control uses the current display/input epoch; media and
file streams will have explicitly authorized per-stream generations. Those
transition state machines remain transport work.

## Pointer geometry

`map_pointer(Rect, (pixel_width,pixel_height), (origin_x,origin_y), point)` uses
**top-left** logical view coordinates and aspect-fit centered content. Convert
AppKit's native coordinate orientation at its adapter boundary; do not apply
backing scale twice. Both view and point must use the same units. Letterbox and
out-of-view points return `None`; closed content edges map to pixel endpoints.
For each axis the interior mapping is `floor(fraction * (pixels - 1))`, then
checked addition of the possibly negative monitor origin. A 1920×1080 frame in
a 1000×1000 view at origin (-1920,0) maps its center to **(-961,539)**.

Dimensions must be finite/positive; frame dimensions are 1..=32768. Nonfinite
coordinates, overflowing monitor endpoints, nonfinite intermediate results,
underflowed scale/content, or geometry collapsed by floating-point precision
are rejected. The limiting aspect-fit axis retains its exact view dimension:
a divide/multiply roundtrip was experimentally shown to create microscopic
false letterboxes and out-of-view hits. Boundary and binary-rational property
tests cover that regression. The function performs no OS normalization for
`SendInput`; the future native adapter owns virtual-desktop normalization.

## Lease API and native integration contract

`Lease::new(id, now_ms)` represents one lease; the future host owns monotonically
increasing, nonzero ID assignment within the session and must revoke/drain an
old lease before replacing it. All times are **host-injected monotonic
milliseconds**, never timestamps taken from remote messages. Deadline is exactly
`now + 1000`; `now >= deadline` is expired. Only a valid live heartbeat renews
it; key/button/pointer activity does not. Regressing time and renewal overflow
close the lease, and constructor overflow fails. No saturating lifetime or
post-deadline heartbeat revival is allowed.

**Safety deviation from the plan:** `validate`, `heartbeat`, `press` and
`release` require explicit `now_ms`. A timer tick is not a precondition for
rejecting an expired event. A missed watchdog therefore cannot admit a late
press. `press` records typed `HeldInput::Key(Key {scan,extended})` or
`HeldInput::Button`; duplicate downs are idempotent and an up removes one entry
at most. Left/right and extended/non-extended inputs stay distinct.

The ledger is for **successfully injected** native inputs only, not physically
held local keys or merely received packets. A serialized host control worker
must:

1. Authenticate and authorize session/generation/lease; sample monotonic time
   immediately before injection and call `validate(id, now)`.
2. For an up, use `is_held` first: never inject an up for an absent entry. For a
   new down, inject first and call `press(id, same_now, input)` only on success;
   for an up, call `release` only after successful native release. A repeated
   down need not add a ledger entry; native key repeat policy is adapter work.
3. Serialize this validate → native call → record sequence with watchdog/revoke
   work using that same timestamp. Do not retain authorization across an async
   wait, queue or reentrant callback. The pure ledger cannot prove OS injection
   succeeded or enforce its caller's serialization.
4. Poll `expire(current_now)` on a dedicated watchdog, and after rejected
   processing; local pause/focus loss/disconnect calls `release_all`.

Wrong IDs do not change deadline/time or remove entries. Failed heartbeats,
expired releases and regressing time leave pending entries intact: `expire`
(or `release_all`) hands them to the host **once** even after the lease has
already become dead. Local `release_all` is intentionally unconditional; a
remote Release must validate its session, generation and lease first. Returned
cleanup vectors are `must_use`; the caller owns them and must retain/retry any
native release failures. Draining a ledger is not proof of actual native key
release, and no native release behavior has been tested by Phase A.

## Deferred manifest protocol (C4)

Before any authorization/open of destination files: receive declared bounded
totals, pages of complete encoded control payload **at most 48 KiB**, then an
end marker/digest; validate the complete manifest, hierarchy, IDs, totals and
digest. Limits are **1024 entries**, **1 GiB per offer**, **depth 32**, checked
before authorizing transfer. Reject incomplete pages, duplicates, missing
parents and conflicting totals. No silent truncation. These are future C4
requirements, **not implemented** by this subset; do not introduce an unbounded
postcard `Vec` when adding manifest pages. File/media framing bounds above do
not implement file authorization, chunks, clipboard, codecs, audio or drag.
