# Custom firmware for the Reolink TrackMix PoE

Reolink's stock firmware 5428 plus two additions:

- **Root SSH** ([dropbear](https://matt.ucc.asn.au/dropbear/dropbear.html)):
  a shell on the camera, which stock firmware does not give.
- **`ptzd`**, a daemon that makes the TrackMix work with
  [Frigate](https://frigate.video/) autotracking:
  - An ONVIF PTZ service with what Frigate autotracking checks for:
    field-of-view RelativeMove, MoveStatus, and the position in GetStatus.
    It drives the pan and tilt motors itself.
  - A stream tap that serves every camera stream straight from the
    encoder's memory over HTTP, raw or as MPEG-TS with audio. Frigate sees
    a move end 0.26 s after the motors stop, against 0.65-0.72 s through
    Reolink's FLV server, so tracking reacts sooner.

No stock file is modified; the only metadata change is the owner and mode of
the empty `/root` directory.

> [!NOTE]
> SSH and ptzd work on the camera, including Frigate autotracking: pan/tilt on
> the wide stream, or pan/tilt and digital zoom on the tele stream
> ([ptzd/docs/zoom.md](ptzd/docs/zoom.md)). ptzd starts at boot. Status and on-camera tests
> T1 to T16: [ptzd/docs/design.md](ptzd/docs/design.md) §1 and §7.

> [!WARNING]
> Only for board `IPC_529SD78MP` (TrackMix PoE). Prepare the SD card before
> flashing. If anything goes wrong, use the SD card recovery (Option 2).

## Requirements

ptzd is built for one setup: **Frigate is the only client of the camera.**
Frigate moves the head through ptzd's ONVIF service and reads every stream
from ptzd's stream tap. Anything else that moves the head or pulls streams
works against it.

- **Reolink's own movers off**, in the Reolink app or web UI: auto-tracking,
  guard position return, patrol and pattern. ptzd turns off the first three
  at startup and every 10 minutes. It cannot turn off a pattern, so it refuses
  every move while one is on. Anything that turns auto-tracking back on, such
  as an auto-tracking switch in a home automation integration, fights ptzd
  until its next check.
- **No other PTZ control while Frigate tracks.** Moves from the Reolink app,
  an NVR or a home automation integration still reach the motors: ptzd
  refuses Frigate's moves while another one runs, and Frigate's tracker does
  not know the head moved.
- **Pan limits and the home preset** are set in the Reolink app, before
  Frigate is calibrated. ptzd keeps every move inside the app's pan limits;
  restart ptzd (`sv restart /mnt/tmp/sv/ptzd`) after changing them.
- **Other viewers through Frigate's go2rtc**, not from the camera. ptzd
  serves at most 4 clients per stream, and Reolink's own RTSP and FLV
  servers add CPU load on the camera.
- **Frigate calibrated on this setup** (`calibrate_on_startup` once), and
  again after a change to `settle_secs` or the detect stream:
  [ptzd/docs/frigate.md](ptzd/docs/frigate.md#calibration).

## Accounts

ptzd has no users of its own. The ONVIF service (port 8899) and the stream tap
(port 8557) accept the camera's own accounts: the same user name and password
as the camera's web UI and the Reolink app. ptzd checks a login by logging in
to the camera's API on localhost and keeps a successful one in RAM only.

- Use the camera account in Frigate's `onvif:` block and stream URLs. Frigate
  needs `tls_insecure: true` so that it sends the password as PasswordText,
  which ptzd needs.
- A login is cached for up to 7 days. After changing or deleting a camera
  account, run `sv restart /mnt/tmp/sv/ptzd` so the old password stops
  working at once.
- Both ports are plain HTTP and carry the password in the clear: trusted
  network only.
- The SSH root password is separate and set with `sshctl passwd` (below).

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

## Frigate

Point Frigate's ONVIF block at port 8899 and its streams at the tap on port
8557. ptzd's defaults (stream tap on, `settle_secs = 0.40`) fit the config in
[ptzd/docs/frigate.md](ptzd/docs/frigate.md), which also explains each setting
and calibration.

> [!IMPORTANT]
> `settle_secs` depends on the detect stream and the Frigate host. With a
> different detect pipeline, test it and set it in `/mnt/para/ptzd/ptzd.conf`:
> [ptzd/docs/frigate.md](ptzd/docs/frigate.md#settle_secs-on-another-setup).

## Documentation

- [firmware/README.md](firmware/README.md): build, verify, flash, recover
- [firmware/docs/ssh.md](firmware/docs/ssh.md): SSH requirements, state, troubleshooting
- [ptzd/README.md](ptzd/README.md) and [ptzd/docs/design.md](ptzd/docs/design.md): the daemon and its on-camera tests
- [ptzd/docs/frigate.md](ptzd/docs/frigate.md): Frigate config for autotracking and the streams
- [ptzd/docs/stream.md](ptzd/docs/stream.md): the stream tap, the encoder rings and the latency measurements
- [research/](research/): firmware format and update paths, motor hardware, and a
  postmortem of a brick caused by an earlier image (fixed before 5433)

## License

MIT, see [LICENSE](LICENSE). Reolink's firmware, and so every built image, is
Reolink's copyright and not covered; do not redistribute built images. Third-party
licences: [firmware/third_party/alpine/README.md](firmware/third_party/alpine/README.md).
