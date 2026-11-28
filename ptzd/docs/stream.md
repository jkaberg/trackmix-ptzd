# ptzd stream tap: low-latency detect stream

ptzd copies the wide sub stream straight out of the encoder's shared-memory
ring and serves it as raw H.264. It skips Reolink's RTSP and FLV servers,
where most of the delay was. Frigate's detector sees a move end about 0.26 s
after the motors stop, against 0.65-0.72 s over FLV. That let `settle_secs`
drop from 1.3 to 0.45, so every autotracking move cycle is about 0.85 s
shorter.

## 1. Where the delay was (2026-11-28, read-only probes on the camera)

| Stage | Median | Max |
|---|---|---|
| Motor start to first moving frame in the stream ring | 165 ms | 275 ms |
| Ring to Reolink's own reader processes | 33-56 ms | 130 ms |
| Ring to decoded on the host, Reolink RTSP | 341 ms | 406 ms |
| Ring to decoded on the host, Reolink FLV via go2rtc | 723-784 ms | 1186 ms |

Capture, ISP and encode happen in Reolink's `device` process. The Novatek
HDAL encoder API (NA51055) is not public, and its settings can only be
changed inside `device`, so that part is fixed. No sign of Reolink's AI
holding frames back was found: 165 ms from motion to an encoded frame fits
sensor readout, ISP and encode at 20 fps. Everything after the ring is
Reolink's servers, and the tap replaces that part.

## 2. The ring (verified on the camera)

- `router` creates SysV shm pairs: a 35792-byte header segment at key K and
  a data ring at key K + 0x4f0 (checked on four pairs). K = 0x11 is the wide
  sub stream: 896x512, H.264 High, no B-frames, checked from the SPS. The
  keys are fixed; shmids change at every boot.
- Header u32 at 0x58 is the ring size (0x280000) and u32 at 0x5c is the write
  offset. Reader slots start at 0x8b8. ptzd attaches `SHM_RDONLY` and never
  registers a slot.
- The data ring is a plain byte ring. A record that reaches the end continues
  at offset 0: an I-frame at 0x278cb8 ran on to 0x7800. Records start on
  8-byte boundaries.
- The writer publishes the write offset while a record is still being
  written, so a record can extend past the offset for a moment.
- The records are Reolink BcMedia, the framing neolink documents for the
  Baichuan protocol (`crates/core/src/bcmedia/de.rs` in
  QuantumEntangledAndy/neolink). Layout:
  - Video record `"Cxdc"`: C is the channel digit, x is 0 for an I-frame and
    1 for a P-frame. It is followed by `"H264"`/`"H265"`, the payload size
    (u32), the additional header size (u32) and the timestamp in µs (u64;
    neolink reads it as u32 plus an unknown word). Then come the additional
    header (64 bytes on P-frames, 72 on I-frames), the Annex-B payload, and
    padding to 8 bytes.
  - `"05wb"` (AAC) and `"01wb"` (ADPCM) carry a u16 length at +4.
  - `"1001"` and `"2001"` (info records) carry their size at +4.
- The ring holds about 40 s of sub stream (one wrap every ~40 s at night).

## 3. Design

A `stream` thread polls the write offset every 1 ms (`stream_poll_us`). It
copies each finished video record out of the ring and passes it to the sinks.

- **HTTP pull** (`stream_port`): HTTP/1.0 `GET`, with Basic auth checked by
  the same cached Reolink login as ONVIF, then a raw Annex-B body.
  `TCP_NODELAY` is set. A client starts at the next I-frame. Each client has
  a 50-frame queue; a client that falls behind is dropped, so the reader
  never blocks on a socket.
- **UDP push** (`stream_udp = ip:port[,ip:port]`): raw Annex-B in datagrams of
  `stream_udp_chunk` bytes (1400 by default), sent to fixed targets. It has no
  listener and needs no auth. It is off by default.

Each frame ends with an access unit delimiter (`00 00 00 01 09 f0`). ffmpeg's
H.264 parser only emits a frame once it sees the start of the next one; the
trailing delimiter is that start, so a frame leaves the demuxer without
waiting about 50 ms for the next frame.

The follower never trusts the ring:
- Records that are not finished yet are left for the next poll.
- An unknown tag, a size out of range, a missing start code, or a timestamp
  that goes backwards or jumps more than 10 s starts a scan forward, 8 bytes
  at a time. The scan ends at the next valid I-frame, and the log counts one
  resync per scan.
- A join at an arbitrary write offset scans the same way without logging.
- If the ring shows no new record for 5 s, the thread reattaches by key.
- A header that claims a record as long as the ring is rejected, not
  waited on. The start code is checked before a payload is copied.
- After each copy the write offset is read again; a frame the writer
  lapped during the copy is dropped ("overrun").

The HTTP side caps connections before auth (`2 x stream_max_clients + 2`).
Each one has a 5 s deadline for the whole request header. `max_clients` is
checked and taken under one lock, and a client that leaves before its first
I-frame frees its slot at once. A failed `accept` backs off 100 ms.

Known limits:
- The copy out of the ring is a plain memcpy of memory another process
  writes. Rust's model calls that a race; the copy is validated and lap
  checked instead.
- Failed logins on the stream port use the same Reolink login rate limit as
  ONVIF, so wrong-password floods on either port delay logins on both.

The stream code never unwraps and never indexes without a bounds check. The
release profile is `panic = "abort"`, so a panic there would also stop motor
control.

### Why this shape (steelman)

- **TCP vs UDP.** The host side of the TCP path is measured below at about
  4 ms, ptzd's own share included. UDP can only save part of the 0.6 ms
  network RTT, and a lost datagram smears the picture until the next IDR
  (1 s GOP). UDP is also blocked here: the router drops UDP that the camera
  VLAN starts toward the LAN (tcpdump on the host saw nothing). The push is
  built but unverified end to end, and it is off.
- **Zero copy.** Copying a 60 KB I-frame out of the ring takes about 0.1 ms
  on the Cortex-A9. The kernel copies again on `send()` either way, and the
  owned copy is what gets validated. ptzd's whole share, from the write
  offset moving to the last `send()`, averages 0.40-0.44 ms (logged once a
  minute).
- **Why not RTSP/RTP?** It would mean more code in ptzd, and ffmpeg's RTSP
  demuxer adds a reorder queue. Frigate stamps frames with the wall clock at
  read time, so container timestamps are not needed; ffmpeg gets
  `-use_wallclock_as_timestamps 1`.
- **Format risk.** The ring format is undocumented by Reolink. Every field is
  checked; on anything unexpected the tap resyncs or stops sending and logs,
  and it never guesses. The firmware image is pinned, so this only matters on
  a reflash.

## 4. Results (2026-11-28, night)

Tilt moves of 0.3 FOV. Each pipeline reads the stream at the same time as
the others. The bench marks a frame as moving when its phase-correlation
shift against the previous frame is above 0.25 px, and times the frame as it
leaves ffmpeg (`latbench.py`).

| Detect path | Start lag | Motor stop to last moving frame (median / max) |
|---|---|---|
| FLV via go2rtc, QSV, fps=10 (before) | ~930 ms | 640-720 / 880-1250 ms |
| Camera RTSP, VAAPI, all frames | 500 ms | 391 / 456 ms |
| Tap, CPU, all frames | 319 ms | 231 / 261 ms |
| Tap, CPU, Frigate's `fps=10` | 379 ms | 288 / 347 ms |
| **Tap, CPU, `framestep=2` (live)** | **347-359 ms** | **260 / 334 ms** (52 moves) |

- **Decoder.** ffmpeg adds 2-3 ms a frame (median 0 frames in flight) with
  CPU or VAAPI decode and `-flags low_delay`. h264_qsv does not start on the
  raw stream and holds one frame by design; VAAPI hwdownload crashes in
  Frigate here. So detect decodes on the CPU, at 4.6% of one host core.
- **Decimation.** Frigate's `fps=10` filter holds each frame until the next
  one arrives. `framestep=2`, set in `output_args.detect`, passes every
  second frame at once: 40 ms better at the median.
- **Margin over 20 moves with `settle_secs = 0.45`:**
  - The last moving frame reached Frigate at least 137 ms before ptzd
    reported IDLE (197 ms median).
  - From the move command to IDLE: 754 ms median. The same move with 1.3 s of
    settle would take about 1.6 s.
- **Not yet measured:** day light, and a full day of soak.

## 5. Frigate side

```yaml
- path: http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@<camera>:8557/
  input_args: [-fflags, nobuffer, -flags, low_delay, -probesize, '32',
               -analyzeduration, '0', -reconnect, '1', -reconnect_streamed, '1',
               -reconnect_delay_max, '2', -f, h264, -use_wallclock_as_timestamps, '1']
  roles: [detect]
# camera level:
hwaccel_args: [-hwaccel, none]
output_args:
  detect: -vf framestep=2,scale=896:512 -threads 2 -f rawvideo -pix_fmt yuv420p
```

Frigate's movement time prediction leads the target by the image delay:
`movement_weights` index 2 = 0.1635 + 0.26 / 0.3005 = 1.0287 (it was 2.1602
for FLV's 0.6 s). When ptzd restarts, ffmpeg reconnects within about 2 s.
