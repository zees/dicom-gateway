# Plan 39 — Acknowledge DIMSE data at once

> *Status: **planned 2026-10-20**, nothing built. Decisions 1–5 below are open.
> A throwaway prototype of step 2 was measured and reverted; see Motivation.*
>
> *Follows the Nagle fix of 2026-09-13, which set `TCP_NODELAY` on every DIMSE
> and HTTP socket the gateway opens or accepts, and plan 38, whose measurements
> showed what that fix cannot reach.*

## Motivation

The 2026-09-13 fix stops the gateway's **own** small writes from waiting for
the peer's delayed ACK. It does nothing for a **peer** that keeps Nagle's
algorithm on — and DCMTK does by default, so every DCMTK-based PACS and
client does unless someone set the `TCP_NODELAY` environment variable.

Such a peer writes a C-STORE-RQ's command and its data set as two small
segments. Nagle holds the second until the first is acknowledged; Linux delays
that acknowledgement by up to ~40 ms when the gateway has nothing to send back,
which it has not — it is waiting for the data set. The PACS's pending C-GET-RSP
followed by the next C-STORE-RQ is a second such pair. Each sub-operation of a
small instance therefore waits about 2 × 41 ms.

Measured 2026-10-20 against a local `dcmqrscp` (DCMTK 3.6.9) during plan 38,
same data and gateway build:

| | 1200 small instances, split over 4 associations | 18 MR instances, one association |
|---|---|---|
| dcmqrscp as installed (Nagle on) | 24.98 s | 105 ms |
| dcmqrscp with `TCP_NODELAY=1` | 0.27 s | 27 ms |
| dcmqrscp as installed, gateway prototype acknowledging at once | 0.26–0.28 s | 24 ms |

The prototype set `TCP_QUICKACK` on the association's socket before every
receive in `collect_pdata` (C-GET only). It removes the stall from the
gateway's side as completely as fixing the PACS does, which the gateway's
operator usually cannot.

Who is affected:

- **C-GET and C-MOVE retrieves from a DCMTK-based PACS**, most of all of small
  objects: RT Plans and Structure Sets, KOs, SRs, presentation states. A large
  image fills whole segments and suffers far less (105 → 27 ms for 18 MR
  images above).
- **DCMTK clients of the gateway's own SCP.** The 2026-09-13 notes record
  41 ms per image for a client that keeps Nagle on (getscu, 142 CT images); the
  same remedy on the SCP side should remove it. Unmeasured.
- **Windows hosts, possibly worse.** Windows' delayed-ACK timer defaults to
  200 ms, not 40. If the same pattern applies, a Windows gateway retrieving
  from a Nagle-on PACS would wait up to 200 ms per pair. Unmeasured; step 0
  asks for it.

## Decisions

1. **Mechanism on Linux.** *Recommended: set `TCP_QUICKACK` before every
   read.* The kernel clears it again as soon as the connection looks
   interactive (the gateway sends a C-STORE-RSP), so setting it once per
   socket does not hold; re-arming per read is the documented use, and costs
   one `setsockopt` per received PDU — nothing next to the PDU itself. The
   alternative, lowering the delayed-ACK timeout per route (`ip route …
   quickack 1`), is an operator's setting the gateway cannot make.
2. **Mechanism on Windows.** *Recommended: `SIO_TCP_SET_ACK_FREQUENCY` = 1 per
   socket, once, next to `disable_nagle`.* It persists for the socket, so no
   per-read call is needed. `windows-sys` is already a dependency; the feature
   `Win32_Networking_WinSock` may need adding. Other platforms: nothing.
3. **Which sockets.** *Recommended: every DIMSE socket the gateway reads from* —
   SCU associations, the C-MOVE sub-operation listener's sessions, and the
   SCP's accepted associations. Not HTTP: the gateway's HTTP peers are
   browsers and HTTP clients, which do not show the pattern, and hyper owns
   those reads.
4. **How the read sites reach the socket.** *Recommended: a trait,
   `AckSocket`, implemented for `TcpStream` and dicom-ul's two rustls stream
   types (client and server), and a bound on the generic DIMSE drivers.*
   dicom-ul opens the sockets itself and fixes the stream types, so wrapping
   the socket to re-arm inside `read` is not possible. The prototype's
   thread-local file descriptor worked, but it is invisible at the read sites,
   has to be set wherever a thread starts driving an association, and is
   wrong if one thread ever reads from two.
5. **Switchable or not.** *Recommended: always on, no setting.* The cost is
   more pure ACK segments on a large transfer — at most one per received
   segment instead of one per two — which is negligible next to the data. A
   setting nobody would turn off is one more thing to document.

## Steps

### 0. Measure first

Linux backend side is measured (table above). Add:

- **SCP side, Linux:** `getscu` (Nagle on, the DCMTK default) retrieving a
  series of small objects and the 142-image CT series from a scratch gateway
  with the archive backend; then the same with `TCP_NODELAY=1` set for getscu,
  which is the stall-free reference.
- **Windows:** the plan 38 backend scenario — a split C-GET of many small
  instances from a Nagle-on dcmqrscp — on a Windows gateway. This tells
  whether the 200 ms timer applies and how much step 4 matters.

Write the figures into this plan.

### 1. `AckSocket`

In `crate::dimse` beside `disable_nagle`:

```rust
/// A socket whose received data can be acknowledged without delay.
pub(crate) trait AckSocket {
    /// Acknowledge what arrives next at once (Linux: TCP_QUICKACK, which the
    /// kernel clears again; call before every read). A no-op elsewhere.
    fn ack_promptly(&self);
}
```

Implemented for `TcpStream` and for `rustls::StreamOwned<ClientConnection,
TcpStream>` / `StreamOwned<ServerConnection, TcpStream>` through their `.sock`.
A failing `setsockopt` is logged once per socket at debug level and otherwise
ignored, as `disable_nagle` does.

The repo avoids a direct `libc` dependency (`service_gui/host.rs` declares
`prctl` by hand). Either declare `setsockopt` the same way or take `socket2`,
already in `Cargo.lock` at 0.6, as a direct dependency; check that its Linux
quick-ack setter exists in that version and which feature it needs. Prefer
`socket2` if it does.

### 2. Re-arm before every read

One helper, used by every DIMSE read the gateway makes:

```rust
pub(crate) fn receive_pdu<S>(assoc: &mut impl Receive<S>) -> Result<Pdu>
where S: AckSocket { assoc.inner_stream().ack_promptly(); assoc.receive() }
```

(Shape to be settled against dicom-ul's client and server association types;
both expose `inner_stream()`.) The read sites:

- SCU: `collect_pdata` (C-GET, C-FIND), `echo::collect_command`, the C-MOVE
  response loop (`drive_cmove_rsp_loop`), `execute_cstore`'s response read.
- C-MOVE listener: its session loop (`move_listener.rs`).
- SCP: the receive helpers in `scp/pdu.rs`.

Each driver's `S: Read + Write + CloseSocket` bound gains `+ AckSocket`. The
`perf::dimse::receiving` wrapper stays where it is: the re-arm belongs inside
it, so its cost counts as receiving.

### 3. Windows

`disable_nagle` (or a sibling called at the same places: SCP accept, C-MOVE
listener accept, SCU after establish) sets `SIO_TCP_SET_ACK_FREQUENCY` = 1 via
`WSAIoctl` under `cfg(windows)`; `ack_promptly` is a no-op there. Not
compilable here — needs the Windows build, as the tray's Windows code did.

### 4. Tests

- `ack_promptly` on a connected loopback `TcpStream` leaves `TCP_QUICKACK`
  readable as set (Linux only).
- A mock PACS that keeps Nagle **on** (std's default) and writes each C-STORE
  sub-operation's command and data set as two writes: a C-GET of 50 small
  instances completes in well under a second. With the stall it takes ≥ 4 s,
  so the margin keeps the test from being timing-flaky. The same shape for the
  SCP side, with a Nagle-on test client.
- The existing suites, unchanged.

### 5. Documentation

The manual's performance notes: the gateway acknowledges DIMSE data at once;
a PACS with Nagle on is no longer a per-instance cost; for DCMTK peers
`TCP_NODELAY=1` remains the fix on their side, which also helps their other
partners.

## Verification

Repeat step 0:

- **Backend, Linux:** the 1200-instance split from a Nagle-on dcmqrscp drops
  from ~25 s to ~0.3 s, as the prototype did; 18 MR images from ~105 to
  ~25 ms.
- **SCP, Linux:** getscu with Nagle on is as fast as getscu with
  `TCP_NODELAY=1`.
- **Windows:** the backend scenario as fast as on Linux.

The real PACS only with Christof's say-so, as for plan 38.

## Out of scope

- The DICOMweb backend and the HTTP frontends: hyper and reqwest own those
  reads, and no stall has been seen there since the 2026-09-13 fix.
- dicom-browser and other clients: they should still set `TCP_NODELAY`
  themselves; this plan only stops the gateway from waiting on them.
- Asking dicom-ul to expose a socket hook upstream, which would let the re-arm
  live in one place. Worth raising; not needed for this.
