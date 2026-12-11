# Testing notes: POCO F8 Ultra, HyperOS 4, Global ROM

Independent interop testing of HyperClix against a Global-ROM Xiaomi
phone. Documented so other Global/EEA testers can compare notes and so
the fixes required for this environment stay traceable.

## Test environment

| Item | Value |
| --- | --- |
| Phone | POCO F8 Ultra |
| Phone OS | Xiaomi HyperOS 4, Global ROM |
| Protocol region (as negotiated) | `eea` (advertised by the phone in its networking sync) |
| PC | Linux desktop, CachyOS, Wayland session |
| PC network | Two interfaces on the same `/24` subnet: wired USB ethernet (preferred route, metric 100) + Wi-Fi (metric 600) |
| GPU decode | AMD Radeon 860M via VA-API (Mesa radeonsi) |
| Daemon profile | `OTHER_PC (21)` (Wi-Fi Direct concurrency unavailable on this radio: one managed interface only) |
| Date | 2026-12-11 |

## Verified working

- Xiaomi account QR sign-in (multi-profile identity, `other-pc`).
- Same-account pairing: physical handshake, certificate verification,
  networking sync, LAN link over KCP.
- Discovery: mDNS (`_lyra-mdns._udp`) and BlueZ BLE advertisement.
- Screen mirroring (`com.xiaomi.mirror:cast`): WFD RTSP negotiation,
  RTP/RTCP video, LPCM audio, HID input, after the fixes below.
- Universal clipboard: bidirectional text sync, after the fixes below.
- MiShare receive channel comes online (`miLyraShareTransfer`).
- The phone lists the PC natively in the HyperOS device hub.

## Fixes required on this setup

Three bugs surfaced on this configuration; each is an isolated commit on
this branch:

1. **Wildcard RTP/RTCP bind** (`fix(media)`): with several interfaces on
   one subnet, the phone delivered RTP to the interface address chosen by
   routing while the socket was bound to the discovery-time address.
   Mirroring stalled at *waiting for video frames* although the phone was
   actively streaming. Binding the pair to `0.0.0.0` fixes it.
2. **Unconditional `pcmanager:universalClipboard` publish**
   (`fix(session)`): the PC only listed its clipboard service once the
   feature was enabled, but the phone only offers its clipboard capability
   to peers that already declare support — a deadlock. Official macOS and
   Windows clients always list the service.
3. **Accept empty capability data** (`fix(clipboard)`): this phone
   advertises `com.milink.service:universalClipboard` with **empty** data
   while clipboard works fine with official clients. Presence of the
   service entry is sufficient; only an explicitly cleared bit is treated
   as disabled.

## System prerequisites (outside the repo)

- A default-deny firewall silently drops the phone-initiated RTP stream
  while the PC-initiated control plane (KCP, RTSP) keeps working, which
  looks like a phone-side failure. Allow inbound LAN UDP on **every**
  interface that can carry the traffic, e.g.:

  ```bash
  sudo ufw allow in on wlan0 from 192.168.178.0/24 proto udp comment 'HyperClix media RTP/RTCP'
  sudo ufw allow in on enp103s0f3u1u4 from 192.168.178.0/24 proto udp comment 'HyperClix media RTP/RTCP (wired path)'
  ```

  Worth noting for a future env-check step: probe for a default-deny
  firewall the way VA-API is probed today.
- `v4l2loopback` is required only for the virtual webcam sink
  (`sudo modprobe v4l2loopback video_nr=10 card_label="HyperClix Camera" exclusive_caps=1`).

## Observed phone advertisement (networking sync)

Raw per-service data bytes as advertised by this phone — useful as a
Global/EEA reference for capability semantics:

```
com.milink.service:PairService=01010101
com.milink.service:NotificationTrans=35010103
com.milink.service:universalClipboard=
com.milink.service:miHandoff=01
com.xiaomi.finddevice:PairService=01010101
com.xiaomi.mirror:cast=0cddfffc
com.xiaomi.mirror:car-cast=0cddfffc
com.xiaomi.mirror:synergy=0cddfffc
com.miui.audiomonitor:DistAudioService=
com.milink.service:WearGesture=02
com.xiaomi.finddevice:findDeviceService_watch_seeker=
com.miui.mishare.connectivity:iOSOneHopShare=
com.android.phone:timezoneRelay=04000000
com.milink.service:FusionDevice=0000000107
com.milink.service:shared_channel=01
com.xiaomi.trustservice:mitrustservice=fe02fe0b
com.miui.mishare.connectivity:miOneHopShareBasic=
com.milink.service:DistDatabaseService=
com.milink.service:cameraControllerService=01
com.milink.service:cameraCommand=01010101
com.xiaomi.finddevice:findDeviceService=0001
com.miui.mishare.connectivity:miOneHopShare=
com.xiaomi.bluetooth:LyraAccountApService=0105000702010000010001
com.xiaomi.smarthome:mijia=
com.milink.service:distributedHardware=
com.miui.mishare.connectivity:miLyraShare=0000625312ffff0103
com.android.camera:cameraPreviewService=02
com.android.phone:relayPhoneCall=02000000
com.miui.mishare.connectivity:miShareBasic=
com.miui.mishare.connectivity:miNfcShare=
com.milink.service:wearInput=02
com.miui.mishare.connectivity:miLyraShareTransfer=
com.milink.service:publicMetadataVersion=0000
```

## Not yet tested on this device

Standalone app windows, MiShare transfers in both directions, phone
camera / virtual webcam, and Wi-Fi Direct (requires a radio with a second
concurrent managed interface).
