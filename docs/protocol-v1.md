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
pointer and wheel integers use zigzag varints. Arrays are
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
| 17 | ViewFinished | session:[u8;16], requested_seconds:u64, capture_elapsed_us:u64, frames_published:u64 |
| 18 | InputReceipt | session:[u8;16], receipt (Renewed=0 or Released=1, then lease_id:u64; DesktopPaused=2 then lease_id:u64, through_capture_us:u64; DesktopUnavailable=3 then through_capture_us:u64) |
| 19 | Text | session:[u8;16], lease_id:u64, scalar:u32 |
| 20 | Wheel | session:[u8;16], lease_id:u64, dx:i32, dy:i32 |
| 21 | ReleaseAck | session:[u8;16], lease_id:u64 |
| 22 | DesktopPulse | session:[u8;16] |
| 23 | Cursor | session:[u8;16], lease_id:u64, shape |
| 24 | Paste | session:[u8;16], lease_id:u64, sender episode:u64, destination episode:u64, offer ID:u64 |

`Cursor` is a coalesced host hint for the current generation and lease.
The six system shapes retain their original tags. `Unconfirmed` (postcard
index 6) indicates three consecutive settled pointer discrepancies. Once
the lease has a pointer hint, a change can also arrive on the periodic
eligibility sample. A hint never renews a lease, acknowledges an event or
proves the foreground application's privilege level. Use matched builds.

`Paste` represents a physical V down or repeat following a confirmed Mac
text offer, not a request to type arbitrary text. It requires the interactive
input lease, held Control, both current text episodes and the same installed
offer and Windows clipboard sequence. A stale down is discarded. V up uses
the normal physical ledger. This checks insertion, not when the target
application reads the clipboard.

`Text` and `Wheel` are client-to-host only, restricted at both ends to the
in-memory input lab and paired control. They use the same session, generation, order and live
lease checks as Pointer. Neither renews a lease nor creates a held input.
Text carries one Unicode scalar value (not UTF-8 bytes); surrogates, values
above U+10FFFF and control characters (U+0000–001F, U+007F–009F) are invalid.
Wheel carries horizontal and vertical motion in units of 1/120 of a notch;
each axis must be in −12,000..=12,000 and both cannot be zero. The logical
receiver counts scalars without retaining text and accumulates signed wheel
totals (saturating at i64 bounds). Only paired control routes these to Windows.
The snapshot's `last_release` identifies the session, generation and lease
of an accepted `Release` after its cleanup is applied. Other cleanup, including
expiry, generation change and disconnect, clears this local witness.

`ViewFinished` is the host's final-lane report for view-only and paired
control. `InputReceipt` is host-only in the input lab and paired control,
not enabled by the input capability alone. A confirmed heartbeat renews
the corresponding active lease; release or watchdog expiry clears it. Late
receipts consume their order slot without affecting any other lease.

`DesktopPaused` is restricted to paired interactive control. It retires the
matching lease when the original desktop stops accepting input. It can
also settle a matching pending local release, but never confirms a voluntary
leave. Unlike a temporary picture gap, it cancels automatic hover recovery.
`DesktopUnavailable` is the paired-only notice when no host lease is
active. It cancels any automatic re-entry and the viewer orders cancellation
of a crossed Acquire. It cannot revoke an unrelated active lease.
Both desktop notices fence every AU through the inclusive capture timestamp
on the shared host video clock, including any already in flight. Only a
strictly newer source can qualify for display after renderer removal.
Use matched builds: older peers reject the unknown tags.

Paired control negotiates `union-control/2` separately from the view-only
profile and requires exactly video + input in both Open and Welcome. Pointer
coordinates are zero-based pixels relative to the selected capture; a button
or wheel action follows its own pointer position. The host supplies the
physical desktop origin. A generation change retires the lease and requires
fresh focus on the new picture. The host suspends input during video teardown
and until the next generation's initial picture is published.

In this profile only, a host can send `CancelAcquire` in response to an
`Acquire` while the picture is unavailable. It echoes the session and
request ID, consumes the request without issuing a lease and is not a
release acknowledgement. A crossed refusal cannot cancel a later request.
Desktop interruptions use the stronger desktop notices instead. The
interactive profile has no fallback to revision 1, which lacked this reply.

Only the paired control host sends `ReleaseAck`, after accepting an ordered
Release for that lease and settling native release obligations. Watchdog
expiry, cancellation and disconnect cannot stand in for that acknowledgement.
A matching acknowledgement permits a still-current local focus return; it
proves neither application delivery nor activation. Neither view-only peer
sends the new input records.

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

### Optional interactive text stream (DU/1)

The host permits one additional client-initiated bidirectional stream only
after interactive admission and explicit host consent. It has no input or
file authority. Control and video never wait for text. The viewer requests
a direction mask. The host returns its intersection with the local mask;
empty or expanded permissions disable the optional stream. Bit 0 is
Mac → Windows; bit 1 is Windows → Mac. Neither endpoint samples clipboard
contents on connection. Each ready episode starts with a native counter.

All integers are big endian. The 56-byte header is `DU`, version byte 1,
tag byte, session ID (16 bytes), generation `u64`, sender episode `u64`,
peer episode `u64`, ID `u64`, payload length `u32`. Only text can carry a
payload. A final byte commits (1) or discards (0) the record. A canceled
partial send can complete its declared length with zero padding and abort.

| Tag | Meaning |
| --- | --- |
| 1 | Hello: ID is direction mask; both episodes zero |
| 2, 3 | Paused or active: ID zero; nonzero sender episode, peer episode zero until learned |
| 4 | Checkpoint: sample local changes before responding; never disclose unchanged text |
| 5 | Text: 0–32,768 bytes UTF-8, no NUL; zero is valid empty text |
| 6, 7 | Negative or positive receipt for the supplied ID; a checkpoint ends with tag 6 (no correlated text) |
| 8 | Native baseline taken for these episodes, ID zero |

Requests and offers use increasing, nonzero IDs within a sender episode.
Both peers must announce active state and echo the other's episode in the
current video generation, then exchange baseline confirmations before
publishing changes. A pause, generation cut or expired peer state
revokes pending text. Ordinary pointer exit is not a clipboard pause.
A write requires a matching native counter and live authority at the
destination. Only a confirmed new native generation earns a positive
receipt; recording that generation suppresses echoes, not future copies of
identical text. Neither transport acceptance nor a write receipt means an
application consumed the clipboard. No clipboard activity renews an input
lease. Session teardown retires the text stream without clearing clipboard
contents. DU/1 uses no B2 `ClipboardOffer`, bulk or file-transfer records.

### Optional interactive image stream (DI/1)

Image consent offers `union-control/2+image/1`; playback consent offers
`union-control/2+audio/1`. An endpoint consenting to both prefers
`union-control/2+image/1+audio/1`, then the image-only, audio-only and base
interactive profiles in that order. A standalone offer advertises only its
exact extension and `union-control/2`. Transport lanes use the negotiated
profile, not the offer. Pinned TLS, Open/Welcome, video and input authority
are unchanged; there is no fallback to another session mode. Without bilateral ALPN
selection, DI/1 has no stream or credit. Matching directions are negotiated
again using the DI/1 Hello, independently of text. An empty intersection has
no clipboard authority.

After authenticated Open/Welcome, client-initiated bidi index 1 is reserved
for DI/1 and DU/1 uses index 2 if separately opted into. Routing uses QUIC
stream indices, not a blocking preamble read. Without DI/1 negotiation DU/1
retains index 1 and the original flow limits. No host-initiated bidi or video
uni stream is consumed. DI/1 uses priority −1 and an additional 640 KiB in
the interactive host-to-client connection window, leaving existing video,
control and text headroom even when the image stream is unread.

DI/1 uses the same 56-byte field layout and commit byte as DU/1, with magic
`DI` and version 1. It uses tag 1 for Hello, 2/3 for pause/active, and 8 for
baseline. A metadata-only tag 5 offers a fresh ID; tag 4 grants one body for
that ID at the receiver's current native counter. Tag 9 carries 1–524,288
bytes of PNG bound to that credit. Duplicate, stale and unsolicited bodies
have no allocation or clipboard authority. Tags 6/7 reject or acknowledge
the ID; tag 10 withdraws it. Only one requested body is outstanding each
way. Generation, peer and native activity cuts discard queued bodies and
require fresh baselines. Neither lane reuses file or audio records.

Receivers require 8-bit, noninterlaced RGBA PNG with only IHDR, IDAT and IEND;
no ancillary chunks, animation, or trailing bytes. The zlib stream must
end with a valid checksum and expand to exactly the declared raster.
Dimensions are at most 4,096 on each side and 4,194,304 pixels total.
Acknowledgement requires a
successful native replacement, not a paste. Union cannot recall data already
committed before it observed a copy, pause or close on the other device.

### Optional playback PCM datagrams

For interactive sessions only, playback activates on the negotiated audio-only
or combined profile. Neither side activates playback on another profile.
Open/Welcome still require exactly video +
input. Audio adds no permitted bidi or uni streams, no stream flow credit,
and no control or clipboard authority.

The host alone sends Audio (`Kind=4`) frames, one per QUIC datagram. Each has
its usual generation and nonzero sequence, then session ID (16 bytes),
nonzero endpoint episode (`u32`), capture time in microseconds since the
host's authenticated session opened (`u64`), sample rate (`u32`), layout
(`u8`: 1 mono, 2 stereo), sample type (`u8`: 1 signed 16-bit, 2 float32), two
zero bytes and the interleaved little-endian samples. All metadata integers
are big-endian. Rates are 8–48 kHz. A block is `floor(rate / 400)` frames. A
metadata-only record denotes exactly one silent block; otherwise the PCM
length must exactly match the declared format. A format change uses a new
endpoint episode. No samples, endpoint IDs or credentials go in logs.

The host retains at most eight blocks and only one outstanding datagram;
it drops audio when a video write owns the writer or the lane is rebinding.
Datagrams share the path's congestion budget but cannot hold or expand
stream credit. Quinn can put an already-queued audio datagram ahead of
stream bytes; the one-packet bound prevents an audio backlog from taking
priority over video. Audio never retries a lost block. The viewer schedules
about 45 ms of playout delay, steers the output cursor gradually for drift,
and discards stale, duplicate, and wrong-scope blocks. It starts its clock
before sending Open, a conservative bound on when the host can start its
clock. Admission delay in this bound counts toward packet age. If that
uncertainty exhausts the playout budget, audio can stay silent: one-way
PCM timestamps cannot distinguish clock offset from time spent in transit.
Metadata-only silence during idle keeps clock tracking active without
sending sample data. Missing data plays as silence. No exact A/V sync or
physical latency guarantee. Desktop loss or disconnect retires audio;
new video alone cannot authorize it again.

### Video and bulk streams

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

Host-to-viewer credit is bounded separately for the two LAN routes.
View-only uses 64 KiB per stream and 192 KiB for the connection. Paired
control uses 640 KiB per stream and 2 MiB for the connection. This allows a
540 kB restart keyframe without waiting for a stream credit update while
still backpressuring a 1.77 MB keyframe. Each connection limit applies
to viewer receive credit and host send allowance, leaving 64 KiB beyond
two video grants and, for control, one optional text stream grant. The
reverse direction, B2 mixed sessions and tap route
retain their own limits. This
does not change the 16 KiB record body, control body cap, application
deadlines or wire encoding. Local write completion is not peer delivery.

Datagrams are disabled except in the optional playback profile. Priority
schedules buffered data; it does not reserve bandwidth. Host retirement clears the published lease and drops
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

## Optional file clipboard extension

File clipboard requires an interactive session and separate opt-in on both
endpoints. A client grants one host-initiated bidirectional stream only when
opted in. The preface is `UF`, extension version `1`, extension identifier
`0x08`, session ID (16 bytes), generation (u64 big endian) and a local direction
mask (1 = send, 2 = receive). The peers intersect opposite permissions before
sending any offers. This is separate from the base capabilities, DU/1 text,
and the unidirectional video lane. View-only and ordinary sessions are unchanged.

The File (`3`) header scopes every turn to the generation and exact sequence.
Each client record permits one host response; peers do not pipeline turns.
Records contain bounded manifest/transfer data, a decision, acknowledgement or
idle marker. `OfferBegin` declares count and bytes, `OfferEntries` carries
complete entries (pages no larger than 8 KiB), and `OfferEnd` carries SHA-256.
The receiver validates the whole manifest, including names, parent hierarchy and
totals (1,024 entries, 1 GiB, depth 32), before offering local approval. No
absolute path crosses the wire. Only the authorized transfer can open staging.
A chunk contains an offer ID, file ID and at most 8 KiB; completion requires
exact byte count and SHA-256 per file, durable close, and a verified tree.
An approved copy expires after 30 seconds without progress or four hours in
all. Only newly received file bytes, verified file completions, and ordered
receipts for new outbound copy records extend the stall deadline.
Cancel, a stalled turn or a retired session/generation discards incomplete
staging. There is no retry or resume across sessions. Clipboard publication of
verified local copies remains a separate local action.

## Experimental drag-copy authority

An interactive admission can opt into drag-copy instead of file clipboard on
that same optional bidirectional grant. Its preface is `UD`, version `1`,
extension identifier `0x08`, then the same session ID, generation and opposing
direction permissions. It never falls back to `UF/1` or the pre-authority drag
preface. No new stream or native input grant is negotiated.

Each ordered turn prefixes the existing file record with `0` (no drag signal)
or a 26-byte signal: one-byte event, one-byte source role, 8-byte offer ID,
8-byte source gesture serial and 8 event-specific bytes. All multibyte values
are big endian. `Bind` accompanies `OfferBegin`; `Position` carries two `u16`
normalized coordinates followed by zeroes and is sent only by the Mac source.
A Windows destination must apply at least one position from the current offer
before sending `Ready` with the applied position turn. The Mac source accepts
only a `Ready` matching its latest sent position. The final Finder drop
callback must still map to that same position; a missing or different point
cancels the gesture instead of releasing over the previous target. In the
reverse direction the Mac signals `Ready` with `u64::MAX` only from its own
live AppKit gesture; the
Windows source sends no positions. Both directions require native target review
and staged-file verification. Later motion invalidates Windows readiness. `Release`
requires a subsequent exact turn after matching readiness and is consumed at
most once by the still-current destination gesture. `Cancel`, `CompleteCopied`
and `CompleteFailed` have zero event data, as do `Bind` and `Release`.

Ready, release and completion are distinct from file verification. An
unapplied or rejected position cannot authorize release. The source gesture
serial crosses the wire; the receiver's local gesture serial and any native
pointer event or window handle do not. This extension does not itself apply
pointer motion or start a shell drag.
