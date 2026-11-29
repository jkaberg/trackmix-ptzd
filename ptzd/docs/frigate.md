# Frigate with ptzd

Settings that gave the lowest tracking latency on Frigate 0.18.3 with an
Intel Core i5-9500, its UHD Graphics 630 iGPU, and an OpenVINO YOLOv9-s 320
detector on the iGPU. Every stream comes from ptzd's stream tap
([stream.md](stream.md)), not from Reolink's RTSP or FLV servers. Other
hardware may need other values.

## Config

```yaml
go2rtc:
  streams:
    trackmix:      # wide lens, HEVC 3840x2160 + AAC, record
      - http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@CAMERA:8557/main.ts
    trackmix_sub:  # wide lens, H.264 896x512, live view
      - http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@CAMERA:8557/sub.ts

cameras:
  trackmix:
    ffmpeg:
      hwaccel_args: [-hwaccel, none]   # detect decodes on the CPU, record copies
      inputs:
        - path: rtsp://127.0.0.1:8554/trackmix
          input_args: preset-rtsp-restream
          roles: [record]
        - path: http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@CAMERA:8557/sub
          input_args:
            - -fflags
            - nobuffer
            - -flags
            - low_delay
            - -probesize
            - "32"
            - -analyzeduration
            - "0"
            - -reconnect
            - "1"
            - -reconnect_streamed
            - "1"
            - -reconnect_delay_max
            - "2"
            - -f
            - h264
            - -use_wallclock_as_timestamps
            - "1"
          roles: [detect]
      output_args:
        detect: -vf framestep=2,scale=896:512 -threads 2 -f rawvideo -pix_fmt yuv420p
        record: preset-record-generic-audio-copy
    live:
      streams:
        Sub: trackmix_sub   # H.264 first: browsers without HEVC can play it
        4K: trackmix
    detect:
      width: 896
      height: 512
      fps: 10
    onvif:
      host: CAMERA
      port: 8899
      user: '{FRIGATE_REOLINK_USER}'
      password: '{FRIGATE_REOLINK_PASSWORD}'
      tls_insecure: true   # makes Frigate send PasswordText, which ptzd needs
      profile: wide
      autotracking:
        enabled: true
        calibrate_on_startup: false
        zooming: disabled
        track: [person, car]
        return_preset: home  # a preset saved on the camera
        timeout: 10
        # Written by calibration (below); these are one camera's values.
        movement_weights: 0.0, 1.0, 0.1597, 0.5219, 0.3684, 0
```

The tele lens has its own rings: `/tele_main.ts` (HEVC 1920x1080) and
`/tele_sub.ts` (H.264 896x512).

ptzd's defaults fit this config: the stream tap on port 8557 and
`settle_secs = 0.40`. Nothing needs setting on the camera. `settle_secs` is
tied to the detect pipeline and the Frigate host; on a different setup,
check it as in [settle_secs on another setup](#settle_secs-on-another-setup).

## Why

| Setting | Why |
|---|---|
| Detect from `/sub` | The motors stop and 0.26 s later (median, 0.33 s max, 52 moves) Frigate has the last moving frame. Over camera RTSP: 0.39 s / 0.46 s. Over HTTP-FLV: 0.65-0.72 s / up to 1.25 s on a stall |
| Record and live from the `.ts` paths | Ring timestamps and AAC audio, through go2rtc as a plain HTTP source. MPEG-TS adds 0.1 ms (sub) and 1.7 ms (main) at the median over raw |
| `-flags low_delay`, `-probesize 32`, `-f h264`, wall-clock timestamps | The raw path has no container: start at once, no frame-threaded decode delay |
| `-hwaccel none` | CPU decode of 896x512 costs about 5% of one core and adds 2-3 ms. Quick Sync holds one frame and does not start on the raw stream; VAAPI fails here (`Failed to sync surface`) |
| `framestep=2` in `output_args.detect` | Replaces Frigate's `fps=10` filter, which holds every frame until the next arrives: 40 ms sooner at the median |
| `fps: 10` | Every second frame of the 20 fps sub stream. 20 fps reaches ffmpeg 20-50 ms sooner, but Frigate's detect loop needs about 65 ms a frame while the head moves, so it falls behind, and the detector does twice the work ([stream.md](stream.md) §4) |
| `settle_secs = 0.40` (default) | ptzd reports the head as moving until Frigate's detect frames stop showing the move. Frigate treats every frame after IDLE as still: a moving one read as still makes it overshoot and swing back and forth. Here the last frame shifted by more than 1 px arrives 0.30 s after the motors stop at worst, and Frigate needs about 65 ms more to dequeue it |
| `zooming: disabled` | Zoom changes only the tele stream, so the tracked wide image never changes size. Tracking with zoom runs on the tele stream: [zoom.md](zoom.md) §5 |

## Tracking with zoom

The config above tracks on the wide lens, without zoom. To track with zoom,
move autotracking to a second camera on the tele lens; one head allows one
tracker. Full config, measurements and open items: [zoom.md](zoom.md) §5.

- Wide camera: as above, with `autotracking.enabled: false`. It keeps
  recording the overview and alerting.
- Tele camera: detect on the raw `/tele_sub` tap with the same input and
  output args as above, record from `/tele_main.ts`, and use `profile: tele`
  and `zooming: absolute`. Relative zoom is off in ptzd by default, because
  Frigate's relative mode over-zooms and its absolute mode would otherwise
  send a stale zoom with every move ([zoom.md](zoom.md) §5). With `type: lpr` it also reads plates from the
  detect frames, which get larger as it zooms onto a car.
- Home preset at zoom 1000: `ptzd ctl zoom 1000`, then
  `ptzd ctl preset set home`. Level 1000 is the whole wide view, so the tele
  camera idles on the overview, zones and masks from the wide camera fit it,
  and `return_preset` zooms back out.
- Calibrate the tele camera once (below). Zoom time comes out close to 0
  (digital zoom, no motor); min and max zoom are 0 and 1.
- Both cameras record. If review is off on the tele camera to avoid double
  alerts, its footage follows the motion retention, not the alert retention.

## Presets

Frigate lists ptzd's own presets (`ptzd ctl preset set NAME`) and the ones
saved in the Reolink app, and calls them as `preset_<name>` with the name
lower-cased. ptzd reads the app presets from `/mnt/para/0_ptz.cfg` on every
request, but Frigate asks for the list only when it starts: restart Frigate
after adding or renaming one in the app. ptzd drives an app preset itself,
with its zoom, inside the app pan limits; a preset saved past a limit stops
at the limit (logged). App presets are changed only in the app. A ptzd preset
hides an app preset with the same name.

## Calibration

Start Frigate once with `calibrate_on_startup: true`; it writes
`movement_weights` into the config. Then set it back to `false`. Calibration
times moves by ptzd's moving state, which `settle_secs` extends, so
calibrate again after changing `settle_secs` or the detect pipeline. Frigate's
docs advise against editing the weights by hand.

Over 40 moves with these settings, the move command reached IDLE in 700 ms
at the median, against about 1.6 s with the FLV detect stream and
`settle_secs = 1.3`. About 0.17 s of the remaining image delay is the
camera's own capture and encode, which ptzd cannot change.

The stream port takes the camera's own accounts (HTTP Basic, checked like
ONVIF) and sends video in the clear, like the camera's RTSP.

## settle_secs on another setup

`settle_secs` must exceed the time from the motors stopping to the last
moving frame reaching Frigate's detect loop, plus one frame of Frigate's
processing. A different detect stream (camera RTSP or FLV instead of the
tap), another decoder, fps or detector, or a slower Frigate host changes
that time. 0.40 s is right only for the config above.

To check it:

1. Calibrate (above), then walk slowly across the frame. If the head swings
   past the subject and back, or keeps correcting a subject that has
   stopped, `settle_secs` is too short.
2. Raise it by 0.05 in `/mnt/para/ptzd/ptzd.conf`, run
   `sv restart /mnt/tmp/sv/ptzd`, calibrate again and repeat.

A value that is too long costs time on every move but does not cause
hunting. Starting points: 0.40 for the stream tap as above, 0.55 for camera
RTSP, 1.3 for FLV (measured: [stream.md](stream.md) §4).
