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
        movement_weights: 0.0, 1.0, 0.1698, 0.5667, 0.3758, 0
```

The tele lens has its own rings: `/tele_main.ts` (HEVC 1920x1080) and
`/tele_sub.ts` (H.264 896x512).

On the camera, in `/mnt/para/ptzd/ptzd.conf`, then `sv restart /mnt/tmp/sv/ptzd`:

```
stream_port = 8557
settle_secs = 0.45
```

## Why

| Setting | Why |
|---|---|
| Detect from `/sub` | The motors stop and 0.26 s later (median, 0.33 s max, 52 moves) Frigate has the last moving frame. Over camera RTSP: 0.39 s / 0.46 s. Over HTTP-FLV: 0.65-0.72 s / up to 1.25 s on a stall |
| Record and live from the `.ts` paths | Ring timestamps and AAC audio, through go2rtc as a plain HTTP source. MPEG-TS adds 0.1 ms (sub) and 1.7 ms (main) at the median over raw |
| `-flags low_delay`, `-probesize 32`, `-f h264`, wall-clock timestamps | The raw path has no container: start at once, no frame-threaded decode delay |
| `-hwaccel none` | CPU decode of 896x512 costs about 5% of one core and adds 2-3 ms. Quick Sync holds one frame and does not start on the raw stream; VAAPI fails here (`Failed to sync surface`) |
| `framestep=2` in `output_args.detect` | Replaces Frigate's `fps=10` filter, which holds every frame until the next arrives: 40 ms sooner at the median |
| `fps: 10` | Every second frame of the 20 fps sub stream |
| `settle_secs = 0.45` | ptzd reports the head as moving until Frigate's detect frames stop showing the move: 0.45 s against 0.334 s worst case over 52 moves. Shorter, and Frigate reads moving frames as still ones and overshoots back and forth |
| `zooming: disabled` | Zoom moves only the tele lens, so the tracked image never changes size |

## Calibration

Start Frigate once with `calibrate_on_startup: true`; it writes
`movement_weights` into the config. Then set it back to `false`. Calibration
times moves by ptzd's moving state, which `settle_secs` extends, so
calibrate again after changing `settle_secs` or the detect pipeline. Frigate's
docs advise against editing the weights by hand.

Over 20 moves with these settings, the move command reached IDLE in 754 ms
at the median, against about 1.6 s with the FLV detect stream and
`settle_secs = 1.3`. About 0.17 s of the remaining image delay is the
camera's own capture and encode, which ptzd cannot change. With a different
detect pipeline, `settle_secs` must still exceed the time from the motors
stopping to the last moving frame reaching Frigate.

The stream port takes the camera's own accounts (HTTP Basic, checked like
ONVIF) and sends video in the clear, like the camera's RTSP.
