# ptzd zoom: the tele stream's digital zoom

ptzd zooms the tele stream itself and offers zoom over ONVIF on the `tele`
profile. Frigate can then autotrack with `zooming: absolute` on the tele
stream. ptzd sends the same internal messages that Reolink's `device` uses.
It does not go through the Reolink HTTP API, needs no login and writes no
flash during live zoom.

**C** = read in `device`'s disassembly (stock 5428), **M** = measured on the
camera (2026-11-29), **U** = unproven, with the test that settles it.

## 1. What the TrackMix zoom is (M)

There is no zoom motor (hw doc §9). Reolink's zoom level runs 1000 to 6000
and is a hybrid of two sensors, as magnification against the wide lens x1000.
Scales were measured by matching ORB features between frames (RANSAC
similarity fit):

| Level | Picture | Scale measured | Model |
|---|---|---|---|
| 1000 | the whole wide view, same frame as the wide stream | 1.000 vs wide | 1 |
| 1500 | crop of the wide sensor | 1.500 vs wide | level/1000 |
| 2000 | crop of the wide sensor | 1.999 vs wide | level/1000 |
| 2600 | crop of the wide sensor | 2.609 vs wide | level/1000 |
| 2700 | tele sensor, uncropped | 2.571 vs wide | tele native |
| 4000 | crop of the tele sensor | 1.484 vs 2700 | level/2700 |
| 5400 | crop of the tele sensor | 2.002 vs 2700 | level/2700 |

- The switch to the tele sensor lies between 2667 (still wide) and 2700.
- The tele lens alone is 2.571x the wide lens, so its FOV is about 40.4°
  against the 39.7° measured in T4. ptzd keeps 39.7 (`tele_fov_h`).
- The wide crop's centre drifts towards the tele axis as the level rises:
  (0.51, 0.52) of the wide frame at 2600. Frigate aims relative to the frame
  it sees, so this does not affect tracking.
- The crop is applied before encoding: tele main and tele sub both show it.
- From the message to the first changed frame (tele main): 120 to 201 ms
  through the encoder (mean about 155), 166 to 248 ms through the PTZ module
  (mean about 195). `device` animates the change; the picture settles 0.27 to
  0.84 s after the message.

## 2. How Reolink does it (C, bc_ptz.cpp and enc.cpp in `device`)

- `ptz_digital_zoom_control` (0x60fac) handles the zoom commands for a camera
  with `support_digital_zoom`: 0x0c zoom in +100 (up to 6000), 0x0b and 0x22
  zoom out -100 (down to 1000), 0x20 absolute.
- The apply step (0x60f44) clamps to 1000..6000, stores the level as the PTZ
  state (read back by `Ptz_get_cur_pos`) and posts `MSG_ENC_DIGITAL_ZOOM`
  (0x1f57) to the encoder module with `{level, track_delay_s}`.
- The same step runs for app presets, cruise, guard return, tracking park
  return and at boot. At boot it restores the level saved in
  `/mnt/para/0_ptz.cfg` and `1_ptz.cfg`.
- After a PTZ-path change, `device` rewrites both cfg files about 31 s later,
  only if the stored position record differs (M, C 0x64e80).
- The encoder handler (0x1f6e4) stores the level and a deadline of
  `track_delay_s` from now. Reolink's own smart tracking pauses while a
  manual zoom is set or the deadline is in the future. ptzd keeps that tracker
  off and sends 0.

## 3. The router (M, C)

`device`'s modules talk over the unix socket `/dev/ROUT`. A client can connect
without registering, send one message, read its ack and close.

- **Do not register.** An unknown module id makes the router exit, and a
  taken id drops that module. ptzd only connects, one connection per message.
- Frame, little endian: a 36-byte header `{magic 0xA5F32C6D, packet_id,
  timeout_ms, flag 2 (send, wait for ack), from 0, to, ack, ret, len}`, then
  the payload `{msg_id, pad, u64 chnbit -1, param_len, params, pad}`.
- The ack has the same packet_id, `ack = 1` and `ret` = the handler's result.
  -10001 is the router's timeout.

| Message | To | Params | Ack | Effect |
|---|---|---|---|---|
| `MSG_ENC_DIGITAL_ZOOM` 0x1f57 | 0x6b (encoder) | `{level, track_delay_s}` | 1.75 ms | crop changes; PTZ state and cfg untouched |
| `MSG_PTZ_COMM_CTRL` 0x1b5c | 0x6a (PTZ) | `{channel, speed 0, cmd 0x20, 0, level}` | 70-100 ms | the app's path: PTZ state, encoder, cfg save after ~31 s |
| `MSG_PTZ_ZF_INFO_GET` 0x1b61 | 0x6a (PTZ) | `{channel}` | 70-100 ms | returns `{6000, 1000, level, 100, 1, 51}` (zoom max, min, current; focus) |

## 4. What ptzd does

`crates/hw/src/rout.rs` sends the messages and `crates/motion/src/zoom.rs`
keeps the state.

- **Live zoom goes to the encoder** (0x1f57): it takes effect about 40 ms
  sooner, the ack comes in under 2 ms instead of 100, and it writes no
  flash. Frigate can zoom several times a second while it tracks.
- **Start:** ptzd reads `device`'s level (0x1b61) and sends that level to the
  encoder too. The encoder may still hold a level from an earlier ptzd run.
  Zoom requests get `NotReady` until this read succeeds; it is retried every
  `zoom_poll_secs`.
- **App changes:** while the zoom is steady, ptzd reads the PTZ level every
  `zoom_poll_secs` (5 s). A value other than the last one read or written
  means the Reolink app or a Reolink preset zoomed: ptzd adopts it.
- **Sync:** once ptzd's level has been steady for `zoom_sync_secs` (10 s) and
  differs from the PTZ state, ptzd writes it through the PTZ module (0x1b5c).
  `device` then shows the same level in the app and restores it at boot. Its
  cfg write about 31 s later is the only flash write, once per resting level.
  If ptzd zoomed during that write, it sends its current level to the encoder
  again, because `device` re-posts the synced level.
- **ONVIF zoom value:** generic 0..1, logarithmic: `level = 1000 * 6^z`. Each
  step of 0.1 is the same magnification (about 1.2x) anywhere in the range,
  so a relative zoom acts the same at both ends. Sensor switch: z = 0.554
  (2700).
- **FOV:** every tele move uses the zoomed FOV: `wide / (level/1000)` below
  2700, `tele / (level/2700)` from 2700. Frigate's pan/tilt offsets are a
  fraction of the frame it sees, so the head turns the right angle at any
  zoom.
- **Move order:** a RelativeMove or AbsoluteMove with both parts moves the
  head first, using the FOV of the frame Frigate measured in, then zooms.
- **Moving state:** `MoveStatus.Zoom` is MOVING for `zoom_settle_secs`
  (1.25 s: the animation plus the 0.40 s pan/tilt settle) after each change
  and IDLE otherwise, never UNKNOWN. Frigate waits on it before it reads the
  next frame as still.
- **ContinuousMove** zooms at `zoom_speed` (0.4 generic/s at velocity 1),
  stopped by Stop, a timeout or the end of the range.
- **Presets** store the level. A preset saved before zoom support has none
  and leaves the zoom as it is. Reolink app presets are listed too, with
  their own level (`posN_d_z`), and ptzd drives the move itself (design.md §3).
- **Tele only:** zoom spaces, `Position.Zoom` and `MoveStatus.Zoom` appear on
  the `tele` profile. A zoom on `wide` gets a Fault, and so Frigate's wide
  camera shows no zoom feature.
- `ptzd ctl zoom LEVEL` (1000..6000) sets a level by hand. `ptzd ctl status`
  shows `zoom_level`, `zoom` and `zoom_moving`.

## 5. Frigate

Frigate (0.18.3, C) offers zoom when the PTZConfiguration has zoom spaces.
`zooming: relative` needs a `TranslationGenericSpace` zoom URI and reads the
zoom level from `Position.Zoom`. Its pan/tilt and zoom go in one
RelativeMove. `zooming: absolute` zooms in a separate AbsoluteMove after the
pan/tilt move is idle, in fixed steps of 1/20 of the range in and 1/10 out.
It means to keep the zoom on the first move of a track, but see below. A
missing `MoveStatus.Zoom` would count as IDLE, so ptzd always sends it.

**Use `zooming: absolute`.** Relative zoom over-zooms, because Frigate 0.18.3
does not use one meaning for the value it sends (C, `autotrack.py`, M, walk
test 2026-11-29):

- Mid-track zoom in and out (`_get_zoom_amount` after the first move) sends
  `1 - |change|`: a subject just below the target size gives +0.966 for a
  wanted change of about +0.06. Frigate's own prediction
  (`zoom_change = (1 - abs(zoom))`) reads it the same way.
- The first zoom of a track sends the change itself: a small subject gives
  +0.157 for a wanted change of about +0.14.

| Move (walk test) | Wanted | Sent | `1 - \|v\|` |
|---|---|---|---|
| mid-track zoom in | +0.063 | +0.966 | +0.034 |
| mid-track zoom out | -0.640 | -0.338 | -0.662 |
| first zoom in | +0.137 | +0.157 | +0.843 |

"Wanted" is the step, in ptzd's generic units, that brings the subject to
Frigate's own target size (`max_target_box`, `zoom_factor` 0.3). ptzd reads
a relative zoom as the ONVIF change itself, so the mid-track +0.966 went to
level 5645 (5.6x) and the subject left the frame, twice in one walk. Reading
`1 - |v|` instead would make every first zoom-in at least 4.3x. Neither
reading fits both, so ptzd keeps the ONVIF meaning and Frigate uses absolute
mode. Frigate's docs advise absolute mode when relative zoom misbehaves.

**ptzd offers no relative zoom by default** (`zoom_relative = false`).
Frigate 0.18.3 builds its RelativeMove template from GetStatus when it
starts (`onvif.py:385`), so the template carries the zoom position of that
moment. In absolute mode it keeps that element, and every pan/tilt
RelativeMove sends it as a relative zoom. Fixed on `dev` for absolute mode by
frigate#24559, after 0.18.3; relative mode still seeds it (C; M, walk 2026-11-29:
Frigate started at level 2668, generic 0.548, and each new track zoomed
1000 to 2668, then 2668 to 6000). With relative zoom off ptzd advertises no
relative zoom space, so Frigate has no `zoom-r`, and ignores a zoom next to
pan/tilt in a RelativeMove (logged at debug). M: Frigate started at 2668,
two pan-only moves from it left the level at 2668.

**Frigate keeps a stale zoom after `return_preset`** (C, U on the camera).
`_move_to_preset` does not clear `motor_stopped`, so the status loop after
it never runs and Frigate's `zoom_level` keeps the last tracked value. The
first move of the next track then sends that value as an AbsoluteMove
(`zoom = current_zoom_level`, sent once pan/tilt has refreshed the real
level), so a track starts at the previous track's zoom. Still on `dev`;
the calibration code clears `motor_stopped` after its preset moves, the
return path does not. Fix proposed in frigate#25118. Test: track, let it return home, start a new track, compare
`Camera zoom level` before the first move with ptzd's level.

Autotracking with zoom has to run on the **tele stream**: Frigate zooms to
keep the subject at a target size in the image it detects on. Tracking on the
wide stream would zoom with no feedback. One head means one tracker: the wide
camera keeps its ONVIF block for the UI but autotracking off.

Two cameras, one per lens: the wide one records and alerts as before; the
tele one tracks with zoom, records the tele main and reads plates. It
detects on the raw `tele_sub` tap for the same low delay as wide tracking.

```yaml
cameras:
  trackmix_tele:
    type: lpr               # dedicated LPR on the detect frames
    ffmpeg:
      hwaccel_args: [-hwaccel, none]
      inputs:
        - path: rtsp://127.0.0.1:8554/trackmix_tele   # go2rtc: /tele_main.ts
          input_args: preset-rtsp-restream
          roles: [record]
        - path: http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@CAMERA:8557/tele_sub
          input_args: [...]   # same raw-tap detect args as in frigate.md
          roles: [detect]
      output_args:
        detect: -vf framestep=2,scale=896:512 -threads 2 -f rawvideo -pix_fmt yuv420p
    detect:
      width: 896
      height: 512
      fps: 10
    objects:
      track: [person, car]  # no license_plate: keeps dedicated LPR on
    onvif:
      host: CAMERA
      port: 8899
      user: '{FRIGATE_REOLINK_USER}'
      password: '{FRIGATE_REOLINK_PASSWORD}'
      tls_insecure: true
      profile: tele
      autotracking:
        enabled: true
        calibrate_on_startup: false   # true for one start, see below
        zooming: absolute
        track: [person, car]
        return_preset: home
        timeout: 10
        movement_weights: 0.0, 1.0, 0.1737, 0.5300, 0.3639, 0.0120
  trackmix:                 # wide: as in frigate.md, with
    onvif:
      autotracking:
        enabled: false
```

- **Home preset:** park the head, `ptzd ctl zoom 1000`, then
  `ptzd ctl preset set home`. The tele stream then idles on the whole wide
  view, as Reolink's own tracker does, and `return_preset` zooms back out.
  Zones and masks drawn on the wide stream fit the tele stream at 1000 (same
  frame). The OSD masks differ: the tele OSD sits in other places.
- **Calibration:** start once with `calibrate_on_startup: true`, then set it
  back. It moves the head and runs zoom 0 → 1 → 0. Measured over two runs:
  min zoom 0, max 1, zoom time 0.003 and 0.012 s. Frigate computes zoom time as a combined
  pan/tilt-and-zoom move minus a zoom-only move. Both end on ptzd's settle,
  so the time is close to 0, which fits a digital zoom with no motor.
  Frigate's docs advise against editing the weights by hand.
- **Plates:** dedicated LPR reads plates from the 896x512 detect frames, so
  they are small at the home view and grow as tracking zooms onto a car
  (U: read rate, walk test below). Detecting on the 1920x1080 tele main
  would give sharper plate frames, but its HEVC decode on the GPU held a
  frame (frigate.md), which delays every tracking move. For a
  fixed plate view instead, turn zoom tracking off and save `home` at the
  zoom that frames the plates.
- The tele recording and live view show the same zoom as the tracker.
- `zoom: false` in ptzd.conf removes zoom from ONVIF altogether.

## 6. Config keys

| key | default | |
|---|---|---|
| `zoom` | true | false: no zoom over ONVIF, no router messages |
| `router_socket` | /dev/ROUT | |
| `zoom_tele_level` | 2700 | first level on the tele sensor (§1) |
| `zoom_settle_secs` | 1.25 | MOVING after a change |
| `zoom_poll_secs` | 5 | reads of `device`'s level |
| `zoom_sync_secs` | 10 | steady time before syncing to `device`; 0 = never |
| `zoom_speed` | 0.4 | ContinuousMove, generic units/s at velocity 1 |
| `zoom_relative` | false | advertise and accept relative zoom (§5) |

The channel is `reolink_channel`.

## 7. Tests and open items

Verified:

- Unit tests (`cargo test`) cover the mapping, the FOV, first contact,
  app-change adoption, sync, sync off, continuous zoom, presets with zoom,
  tele-only zoom over ONVIF, and the router frame and ack format.
- Frigate 0.18.3's own `OnvifController` against a mock ptzd: features
  `zoom`, `zoom-r`, `zoom-a` on tele and none on wide (`zoom-r` only with
  `zoom_relative = true`). Relative, absolute
  (Frigate's scalar `Zoom` form), continuous zoom and preset calls all work.
- On the camera: ptzd reads the level at start; `ctl zoom` gives the scales
  of §1; a level held for 13 s was synced, and 0x1b61 read it back; a PTZ-path
  change (as the app makes) was adopted within the poll time.
- Frigate on the camera: calibration with zoom completed twice with the same
  result (above). Frigate's ZOOM_IN, Stop and `preset_home` commands (as its
  UI sends them) zoomed 1000 to 1379, held, and returned to 1000.

Open (U):

- Live autotracking with `zooming: absolute`: walk the driveway, watch the
  tele stream zoom in step by step, keep the subject in frame, and return to
  `home` at 1000 after `timeout`; drive a car in and check that a plate is
  read. The first walk (relative mode) verified pan/tilt tracking on the tele
  stream (4 tracks, moves idle in 0.6-0.7 s, each return home at 1000) and
  showed the over-zoom above.
- Boot: after a reboot `device` restores the synced level, and ptzd reads the
  same one. Test: zoom, wait 45 s, reboot, then `ctl status`.
- A Reolink preset at the level ptzd last synced changes the picture only
  through the encoder, so ptzd does not see it. Test: save an app preset at
  a ptzd-synced level, zoom with ptzd, call the preset, compare
  `ctl status` with the picture.
- Where `device` applies the crop is not located (no second
  `hd_videoproc_set` caller found).
- Once, right after the first PTZ-path test, the tele stream showed the
  uncropped tele view at level 1000. Four repeats did not reproduce it.

Not used: the Reolink HTTP API would need a login and a round trip through
Reolink's web server for every step. The PTZ-module path for live zoom is
slower to ack (70-100 ms, which blocks Frigate's move call) and saves to
flash after each pause.
