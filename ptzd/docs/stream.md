# ptzd stream tap: low-latency camera streams

ptzd copies the camera's streams straight out of the encoder's shared-memory
rings and serves them over HTTP, as raw H.264/H.265 or as MPEG-TS with the
AAC audio. It skips Reolink's RTSP and FLV servers, where most of the delay
was. Frigate's detector sees a move end about 0.26 s after the motors stop,
against 0.65-0.72 s over FLV. That let `settle_secs` drop from 1.3 to 0.40,
so every autotracking move cycle is about 0.9 s shorter.

| Path | Ring | Stream |
|---|---|---|
| `/sub` (also `/`) | 0x11 | wide sub, H.264 High 896x512, ~20 fps, ~0.6 Mbit/s |
| `/main` | 0x10 | wide main, HEVC 3840x2160, 25 fps, ~7 Mbit/s |
| `/tele_main` | 0x1f | tele main, HEVC 1920x1080, 20 fps, ~4.4 Mbit/s |
| `/tele_sub` | 0x20 | tele sub, H.264 896x512, 20 fps |

A path is raw Annex-B (`video/h264` or `video/h265`). The same path with
`.ts` (`/main.ts`) is MPEG-TS (`video/mp2t`) with the ring's timestamps and
its AAC audio. Raw is for detect; TS is for recording and live view.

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
  a data ring at key K + 0x4f0 (checked on four pairs). The table above maps
  the keys, each checked from its SPS/VPS and a 20 s dump through the
  follower (`examples/ringdump.rs`); none has B-frames. 0x16/0x17 and
  0x25/0x26 exist but stay empty (probably the on-demand ext and mobile
  streams). The keys are fixed; shmids change at every boot.
- Header u32 at 0x58 is the ring size (0x280000 for the subs, 13.6 MB for
  the mains) and u32 at 0x5c is the write offset. Reader slots start at 0x8b8. ptzd attaches `SHM_RDONLY` and never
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
  - `"05wb"` is AAC: a u16 length at +4 (repeated at +6), then one ADTS
    frame at +8, AAC-LC 16 kHz mono (1024 samples, 64 ms). It has no
    timestamp. `"01wb"` (ADPCM) has the same length field and is skipped.
  - `"1001"` and `"2001"` (info records) carry their size at +4.
- The ring holds about 40 s of sub stream (one wrap every ~40 s at night).

## 3. Design

One reader thread per ring polls its write offset every 5 ms
(`stream_poll_us`) while the ring has a client, and every 20 ms while it has
none. Idle rings stay attached, so codec and audio are known before the
first TS client arrives. Each finished record is copied out of the ring and
handed to that ring's clients.

- **HTTP** (`stream_port`): HTTP/1.0 `GET`, with Basic auth checked by the
  same cached Reolink login as ONVIF, then the body. `TCP_NODELAY` is set. A
  client starts at the next I-frame. Each client has a 100-record queue
  (about 2.5 s of video and audio); a client that falls behind is dropped, so
  the reader never blocks on a socket.
- **Raw**: each frame is written as it left the ring, with an access unit
  delimiter appended (H.264 `00 00 00 01 09 f0`, H.265
  `00 00 00 01 46 01 50`). ffmpeg's parser only emits a frame once it sees
  the start of the next one; the trailing delimiter is that start, so a frame
  leaves the demuxer without waiting a frame interval for the next one.
  Audio records are not sent.
- **MPEG-TS** (`ts.rs`): one program, video on PID 0x100 (stream type 0x1b
  or 0x24, PCR there), ADTS AAC on 0x101 (0x0f). PAT and PMT go before every
  I-frame. Video PTS comes from the ring's µs timestamps, DTS = PTS. Audio
  PTS counts samples from the video clock and is re-anchored when it drifts
  more than 300 ms. A ring clock that steps back or jumps over 1 s (encoder
  restart, reattach) re-bases the PTS, so it keeps counting for a client that
  stays connected. I-frames set the random access indicator. Each frame is
  muxed when it leaves the ring, the same as raw, with the same trailing
  delimiter.

The follower never trusts the ring:
- Records that are not finished yet are left for the next poll.
- An unknown tag, a size out of range, a missing start code, or a timestamp
  that goes backwards or jumps more than 10 s starts a scan forward, 8 bytes
  at a time. The scan ends at the next valid I-frame, and the log counts one
  resync per scan.
- A join at an arbitrary write offset scans the same way without logging.
- If the ring shows no new record for 5 s, the thread reattaches by key.
- A header that claims a record as long as the ring is rejected, not
  waited on. The start code is checked before a payload is copied; an audio
  payload must start with an ADTS sync word.
- After each copy the write offset is read again; a frame the writer
  lapped during the copy is dropped ("overrun").

The HTTP side caps connections before auth (`stream_max_clients` x rings
+ 2). Each one has a 5 s deadline for the whole request header.
`stream_max_clients` is per ring, checked and taken under one lock, and a
client that leaves before its first I-frame frees its slot at once. A failed
`accept` backs off 100 ms.

Known limits:
- The copy out of the ring is a plain memcpy of memory another process
  writes. Rust's model calls that a race; the copy is validated and lap
  checked instead.
- Failed logins on the stream port use the same Reolink login rate limit as
  ONVIF, so wrong-password floods on either port delay logins on both.
- MPEG-TS read straight by ffmpeg: its parser starts the next frame at the
  trailing delimiter, so every frame carries the previous frame's PTS (one
  frame early), and the frame after an I-frame repeats its PTS once a GOP.
  go2rtc takes PES timestamps as they are; its output is exact.
- A frame over 65527 bytes (4K I-frames, once a GOP) goes in one unbounded
  PES. ffmpeg and go2rtc hand such a PES on only when the next one starts,
  one frame interval later. Splitting it into bounded PES was tried: go2rtc
  1.9.14 took each part as a frame and the HEVC decode broke.

The stream code never unwraps and never indexes without a bounds check. The
release profile is `panic = "abort"`, so a panic there would also stop motor
control.

Poll interval against ptzd's CPU, three clients, 30 s each (2026-11-29):

| `stream_poll_us` | ptzd, share of one core | Added delay, average / max |
|---|---|---|
| 1000 | 12.8% | 0.5 / 1 ms |
| 2000 | 10.2% | 1 / 2 ms |
| **5000 (default)** | **8.3%** | **2.5 / 5 ms** |
| 10000 | 7.2% | 5 / 10 ms |

Most of the cost at 1 ms is wakeups (kernel time); the rest is copying and
`send()`. 5 ms costs about 1% of the 0.3 s image delay.

### Why this shape (steelman)

- **No UDP.** The host side of the TCP path is measured below at about
  4 ms, ptzd's own share included. UDP could only save part of the 0.6 ms
  network RTT, and a lost datagram smears the picture until the next IDR
  (1 s GOP). The router here also drops UDP that the camera VLAN starts
  toward the LAN. An earlier UDP push was removed.
- **Zero copy.** Copying a 60 KB I-frame out of the ring takes about 0.1 ms
  on the Cortex-A9. The kernel copies again on `send()` either way, and the
  owned copy is what gets validated. ptzd's whole share, from the write
  offset moving to the last `send()`, averages 0.40-0.44 ms (logged once a
  minute).
- **Why not RTSP/RTP?** It would mean more code in ptzd, and ffmpeg's RTSP
  demuxer adds a reorder queue. For detect, Frigate stamps frames with the
  wall clock at read time, so container timestamps are not needed; ffmpeg
  gets `-use_wallclock_as_timestamps 1`. Recording needs real timestamps and
  the audio, which MPEG-TS carries with a few hundred lines and no state
  beyond continuity counters; go2rtc reads it over HTTP as is.
- **No transcoding.** The main streams stay HEVC: the encoder is only
  reachable inside `device` (above), and the Cortex-A9 cannot encode 4K in
  software.
- **Format risk.** The ring format is undocumented by Reolink. Every field is
  checked; on anything unexpected the tap resyncs or stops sending and logs,
  and it never guesses. The firmware image is pinned, so this only matters on
  a reflash.

## 4. Results (2026-11-28, night)

Tilt moves of 0.3 FOV. Each pipeline reads the stream at the same time as
the others. The bench marks a frame as moving when its phase-correlation
shift against the previous frame is above 0.25 px, and times the frame as it
leaves ffmpeg.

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

### 2026-11-29 (night): 20 fps detect and `settle_secs = 0.40`

Same bench, 30 moves per run, both pipelines read at the same time:

| Detect | Last frame shifted >0.25 px | >1 px | >4 px |
|---|---|---|---|
| `framestep=2`, 10 fps (live) | 262 / 326 ms | 259 / 299 ms | 177 / 258 ms |
| All frames, 20 fps, `-vf scale` override | 241 / 276 ms | 232 / 276 ms | 149 / 225 ms |
| Frigate's own `fps=20` filter | 281 / 342 ms | | |

20 fps is 20 ms sooner at the median and 50 ms at the worst, but Frigate is
not faster with it. While the head moves, Frigate's detect loop needs about
65 ms a frame (detection on the tracked object plus its motion estimator,
from its debug log). At 20 fps a frame comes every 50 ms, so the queue grows
during every move, and the loop has twice the detector work. 10 fps stays.

Frigate takes the newest frame its detect loop has dequeued as the end of the
move (`stop_time`). A moving frame that is still queued when ptzd reports
IDLE is read as a still one. So `settle_secs` must exceed the last moving
frame plus about one frame of processing: 0.30 s + 0.065 s here. With
`settle_secs = 0.40` (40 moves, `stream_poll_us = 5000`):

- The last frame shifted by more than 1 px reached ffmpeg at least 113 ms
  before IDLE (147 ms median); for 0.25 px, at least 70 ms.
- From the move command to IDLE: 700 ms median (754 ms with 0.45).

MPEG-TS against raw, same ring, read at the same time and matched frame by
frame on decoded content, 30 s each:

| Ring | Frames matched | TS minus raw, median | p90 | max |
|---|---|---|---|---|
| sub | 310 | +0.1 ms | +1.0 ms | +12 ms |
| main | 705 | +1.7 ms | +37 ms | +88 ms |

The main tail is two software 4K HEVC decoders sharing the bench host, plus
the unbounded I-frame PES (§3) once a GOP. go2rtc 1.9.14 reads all four `.ts`
paths with HTTP Basic in the URL: codecs and AAC detected, 8 s captures
decode with no errors. ptzd uses 6.8% of the camera's CPU while serving
detect, the main and both tele streams (1 ms poll; see §3 for 5 ms).

## 5. Frigate side

Config, the reasons for each setting and calibration: [frigate.md](frigate.md).
When ptzd restarts, ffmpeg and go2rtc reconnect within about 2 s.
