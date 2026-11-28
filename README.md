# Custom firmware for the Reolink TrackMix PoE

Reolink's stock firmware 5428 plus root SSH ([dropbear](https://matt.ucc.asn.au/dropbear/dropbear.html))
and `ptzd`, an ONVIF PTZ daemon for [Frigate](https://frigate.video/) autotracking.
No stock file is modified; the only metadata change is the owner and mode of the
empty `/root` directory.

> [!NOTE]
> SSH and ptzd work on the camera, including Frigate autotracking (pan/tilt; zoom
> is not usable). ptzd starts at boot. Status and on-camera tests
> T1 to T16: [ptzd/docs/design.md](ptzd/docs/design.md) §1 and §7.

> [!WARNING]
> Only for board `IPC_529SD78MP` (TrackMix PoE). Prepare the SD card before
> flashing. If anything goes wrong, use the SD card recovery (Option 2).

## Installation

Reolink's firmware is not included. Download stock 5428 as described in
[firmware/stock/README.md](firmware/stock/README.md); the build checks its sha256.
Then build the images as root with `firmware/build.sh` (requirements in
[firmware/README.md](firmware/README.md)). Output in `firmware/build/image/`:

| File | What |
|---|---|
| `IPC_529SD78MP.5435_2604282150.pak` | Custom image |
| `IPC_529SD78MP.5431_2604282150.pak` | Rollback: stock 5428, only the rootfs version label raised |

### Option 1: Web UI (normal)

1. Copy `firmware/stock/upgrade/` to a FAT SD card as `/upgrade`.
2. In the web UI turn automatic updates off.
3. Open the firmware upgrade page, leave "reset configuration" unticked.
4. Upload the 5435 file. Keep power on until the camera is back.
5. The UI still reports 5428 because the app is unchanged. `cat /etc/custom_fw`
   over SSH shows the custom build.

### Option 2: SD card (recovery)

1. Put the SD card from Option 1 in the camera, power off.
2. Hold reset while powering on.
3. U-Boot writes stock 5428 from the card. **This erases the camera's settings.**
4. To go back to stock while the web UI still works, upload the 5431 rollback file
   instead.

### Is it safe to flash?

- The image replaces only the rootfs. Bootloader, kernel and Reolink's app are
  byte-identical to stock and never written; U-Boot checks every section's CRC
  before it erases anything.
- No stock file is changed; SSH and ptzd are added files started by two extra
  boot scripts. Both wait for the settings partition and never block boot.
- Flashing through the web UI and SD card recovery have both been done on this
  camera.
- If the camera dies within 5 minutes of starting ptzd, the next boot skips ptzd
  once, so a fault in ptzd cannot cause a reboot loop.

## Initial setup

Log in with `ssh root@CAMERA`, password `reolink`.

> [!IMPORTANT]
> The default password is public and identical on every camera. Change it first and
> keep the camera off the internet.

| Task | Command | Notes |
|---|---|---|
| Change password | `sshctl passwd` | 8 to 100 characters, stored as sha512 |
| Add a key | `cat key.pub \| ssh root@CAMERA 'cat >> /root/.ssh/authorized_keys'` | `ssh-copy-id` does not work |
| Keys only | `sshctl password-off` | refused until a key is stored |
| Passwords back on | `sshctl password-on` | |
| Turn ptzd off | `touch /mnt/para/ptzd/disabled; sv down /mnt/tmp/sv/ptzd` | stays off after reboot |
| Turn ptzd on again | `rm /mnt/para/ptzd/disabled; reboot` | |

> [!TIP]
> No answer on port 22 right after boot: wait a minute. SSH waits for the settings
> partition and, on the first start, for the kernel random generator.

> [!WARNING]
> Use `sshctl passwd`, not `passwd`. Busybox `passwd` stores a DES hash, which uses
> only the first 8 characters.

## After setup

Settings live in `/mnt/para/ssh` and survive reboots. A factory reset brings back
the default password and a new host key. Logs are in `/mnt/tmp/custom-ssh.log` and,
for ptzd, `/tmp/log/ptzd/current`. IPv4 only, no SFTP or forwarding: copy files with
`ssh root@CAMERA 'cat > /mnt/tmp/f' < f`.

> [!TIP]
> ptzd's ONVIF port 8899 is plain HTTP on every interface. Keep the camera on a
> trusted network.

## Frigate settings

These settings gave the lowest tracking latency on Frigate 0.18.3 with an Intel
Core i5-9500, its UHD Graphics 630 iGPU, and an OpenVINO YOLOv9-s 320 detector on
the iGPU. Detect reads ptzd's stream tap: raw H.264 copied straight out of the
camera's encoder ring, past Reolink's RTSP and FLV servers
([ptzd/docs/stream.md](ptzd/docs/stream.md)). Other hardware may need other values.

```yaml
go2rtc:
  streams:
    trackmix:      # wide lens, HEVC 3840x2160, record only (enhanced FLV, ffmpeg 8)
      - ffmpeg:https://CAMERA/flv?port=1935&app=bcs&stream=channel0_main.bcs&user={FRIGATE_REOLINK_USER}&password={FRIGATE_REOLINK_PASSWORD}
    trackmix_sub:  # wide lens, H.264 896x512 at 20 fps, live view
      - ffmpeg:https://CAMERA/flv?port=1935&app=bcs&stream=channel0_sub.bcs&user={FRIGATE_REOLINK_USER}&password={FRIGATE_REOLINK_PASSWORD}

cameras:
  trackmix:
    ffmpeg:
      hwaccel_args: [-hwaccel, none]   # detect decodes on the CPU, record copies
      inputs:
        - path: rtsp://127.0.0.1:8554/trackmix
          input_args: preset-rtsp-restream
          roles: [record]
        - path: http://{FRIGATE_REOLINK_USER}:{FRIGATE_REOLINK_PASSWORD}@CAMERA:8557/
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
        # After calibrating, raise index 2 by 0.26 / index 3 so the lead also
        # covers the image delay (here 0.1635 -> 1.0287).
        movement_weights: 0.0, 1.0, 1.0287, 0.30050986691705117, 0.29910208295135254, 0
```

On the camera, in `/mnt/para/ptzd/ptzd.conf`, then `sv restart /mnt/tmp/sv/ptzd`:

```
stream_port = 8557
settle_secs = 0.45
```

| Setting | Why |
|---|---|
| Detect from ptzd's stream tap | The motors stop and 0.26 s later (median, 0.33 s max) Frigate has the last moving frame. Over camera RTSP: 0.39 s / 0.46 s. Over HTTP-FLV: 0.65-0.72 s / up to 1.25 s on a stall |
| `-flags low_delay`, `-probesize 32`, `-f h264`, wall-clock timestamps | The tap is raw H.264 with no container: start at once, no frame-threaded decode delay |
| `-hwaccel none` | CPU decode of 896x512 costs about 5% of one core and adds 2-3 ms. Quick Sync holds one frame and does not start on the raw stream; VAAPI fails here (`Failed to sync surface`) |
| `framestep=2` in `output_args.detect` | Replaces Frigate's `fps=10` filter, which holds every frame until the next arrives: 40 ms sooner at the median |
| `fps: 10` | Every second frame of the 20 fps sub stream |
| `settle_secs = 0.45` | ptzd reports the head as moving until Frigate's detect frames stop showing the move. The last moving frame arrived at least 137 ms before IDLE over 20 moves. Shorter, and Frigate reads moving frames as still ones and overshoots back and forth |
| `zooming: disabled` | Zoom moves only the tele lens, so the tracked image never changes size |

Calibrate once: start Frigate with `calibrate_on_startup: true`, which writes
`movement_weights` into the config, then set it back to `false`. Calibration times
moves by ptzd's moving state, which `settle_secs` extends.

With these settings a move command reaches IDLE in about 0.75 s, against 1.6 s with
the FLV detect stream and `settle_secs = 1.3`. About 0.17 s of the remaining image
delay is the camera's own capture and encode, which ptzd cannot change. With a
different detect pipeline, `settle_secs` must still exceed the time from the motors
stopping to the last moving frame reaching Frigate.

> [!NOTE]
> The stream port takes the camera's own accounts (HTTP Basic, checked like ONVIF)
> and sends H.264 in the clear, like the camera's RTSP. ptzd also has a UDP push
> (`stream_udp`), off by default; it is unverified end to end.

## Documentation

- [firmware/README.md](firmware/README.md): build, verify, flash, recover
- [firmware/docs/ssh.md](firmware/docs/ssh.md): SSH requirements, state, troubleshooting
- [ptzd/README.md](ptzd/README.md) and [ptzd/docs/design.md](ptzd/docs/design.md): the daemon and its on-camera tests
- [ptzd/docs/stream.md](ptzd/docs/stream.md): the low-latency detect stream tap, the encoder ring and the latency measurements
- [research/](research/): firmware format and update paths, motor hardware, and a
  postmortem of a brick caused by an earlier image (fixed before 5433)

## License

MIT, see [LICENSE](LICENSE). Reolink's firmware, and so every built image, is
Reolink's copyright and not covered; do not redistribute built images. Third-party
licences: [firmware/third_party/alpine/README.md](firmware/third_party/alpine/README.md).
