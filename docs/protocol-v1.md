# Union protocol v1 — portable and loopback contract

`union-core` owns framing, the closed control vocabulary, pointer geometry and
authority decisions; its APIs are synchronous and perform no I/O. `union-net`
adds B1 pairing and B2 session transport. The [B2 verification](validation/phase-b2-session.md)
is loopback-only, not a connected native desktop or a complete B/C protocol.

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
fields are not a bypass. No parser allocates from an unchecked wire length.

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
| 9 | Open | version:u16, instance:[u8;16], capabilities:u32 |
| 10 | Welcome | version:u16, instance:[u8;16], session:[u8;16], capabilities:u32 |
| 11 | CancelAcquire | session:[u8;16], request_id:u64 |
| 12 | ClipboardOffer | session:[u8;16], offer_id:u64, format, bytes:u32 |
| 13 | ClipboardAck | session:[u8;16], offer_id:u64, accepted:bool |
| 14 | TransferAuthorize | session:[u8;16], offer_id:u64, ticket_id:u64 |
| 15 | DragState | session:[u8;16], ticket_id:u64, phase |
| 16 | GenerationChanged | session:[u8;16], generation:u64 |

Button tags: Left=0, Right=1, Middle=2, X1=3, X2=4. Open and Welcome
capabilities are video=1, input=2, bulk=4; zero is allowed, unknown bits are
rejected. Legacy Hello supports only video and input and is not the B2 handshake.
Hello, Open and Welcome require version 1. Instance/session IDs must not be
all zero; validated lease, request, offer and ticket IDs must be nonzero.
Clipboard formats are Utf8=0 and Files=1. Declared size is nonzero and capped
at 32 KiB for Utf8 or 1 GiB for Files. Drag phases are Offered=0, Ready=1,
Committed=2, Cancelled=3. Clipboard, transfer and drag
messages have validated metadata shapes only and are deferred at B2 dispatch;
neither they nor the bulk bit grant native clipboard or filesystem access.

Hello `{version:1, capabilities:3}` is `00 01 03`. Pause is tag `08` followed
by exactly 16 session bytes. Golden header/Hello/Pause/Key tests pin the layout.

## B2 session opening and stream binding

After B1 pinned mutual TLS, the client opens one bidirectional control stream.
It sends `Open` at generation 0, sequence 0. The host checks the locally
configured peer instance, admits at most one owner, and replies with `Welcome`
at generation 1, sequence 0, a freshly generated nonzero random session ID, and
the capability intersection. The client checks its locally configured host
instance and the negotiated capabilities. The host retains its admission token
locally. A second connection cannot replace the admitted owner.

Established control frames have a 64-byte body cap enforced before the body is
read. Authority checks use the decoded header and message together. The host
accepts input only for the current session, generation and lease. Only a live,
matching heartbeat renews the lease. A valid late acknowledgment can retire
its lease ID without restoring focus. `GenerationChanged` announces the exact
successor in the previous generation; control sequences restart at 0 only
after that transition.

Video (host to client, once per generation) and bulk (one active lane per
direction) use unidirectional QUIC streams, independently of control. Their
25-byte preamble is one byte of kind (Video=2, Bulk=3), 16 session bytes, then
the generation as big-endian `u64`. Each record uses the fixed frame header:
Video has header kind Video, bulk has header kind File. B2 caps each data
record body at 16 KiB, below the general framing ceilings above. Receiving a
future-generation preamble can reserve a bounded candidate but never authorizes
delivery before verified control reaches that generation. Canceling a data
accept discards retained preamble candidates.

| QUIC bound | B2 value |
| --- | --- |
| Per-stream receive credit | 16 KiB |
| Connection send and receive windows | 64 KiB each |
| Concurrent incoming bidi/uni streams | Host 1/1; client 0/2 |
| Send priorities (control/video/bulk) | 2/1/0 |
| Idle timeout | 10 seconds |

Datagrams and audio are disabled. Priority schedules buffered data; it does
not reserve bandwidth. Host retirement clears the published lease and drops
application-owned I/O before readmission. Quinn connection draining is distinct
from application resource retirement. The native input and codec paths remain
unwired in B2.

## Sequence and generation ownership

`SendSequence::new(0)` starts at zero; `reserve` consumes a number even if a send
subsequently fails. `u64::MAX` can be used once; all further reservations fail
with `SequenceExhausted`, never wrap. End that generation/session rather than
reuse an identifier. The B2 lease/request/generation allocators also use
checked monotonic assignment; exhaustion does not wrap authority identifiers.

Create `ReceiveOrder` with the **locally expected** kind and generation, not
values adopted from an untrusted header. `accept` revalidates the header,
requires exact kind/generation, and strictly increasing sequences (gaps are
allowed; repeats, regressions and wraparound are not). It rejects stale/future
generations before dispatch and does not advance on rejection. Data order is
checked before reading the bounded body; for control, check header kind and
size, read and decode the fixed-cap body, then validate order before dispatch.
A malformed body ends the affected stream or session rather than resetting
history. Create a fresh validator only after an authorized transition. Control
and B2 data lanes use the current display/input generation.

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

`Lease::new(id, now_ms)` represents one lease; the host owns monotonically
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
release, and no native release behavior has been tested in B2.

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
