# AA Proxy Wireless

An Android port of [aa-proxy-rs](https://github.com/aa-proxy/aa-proxy-rs). Many thanks to the aa-proxy-rs developers, whose work this app is based on.

## How it differs from aa-proxy-rs

- **No intermediate device.** The proxy runs directly on the phone; no extra hardware such as a Raspberry Pi is needed.
- **Wireless only.** The app talks to the head unit wirelessly (Bluetooth and Wi-Fi), not over USB, so only head units with wireless Android Auto are supported.

## Requirements

- Android 13 (API 33) or newer (`arm64-v8a`).
- A head unit that supports wireless Android Auto.

## Features

- **Auto-start** via Companion Device Manager when one of the selected paired cars connects.
- **Screen density (DPI)** override for the Android Auto display.
- **No tap restriction** — hides vehicle speed from Android Auto so tap and scroll limits are not triggered while driving.
- **Video in motion** — hides vehicle motion sensors from Android Auto so video can play while driving. *Warning: watching video while driving is dangerous and may be illegal; the driver is solely responsible.*
- **Developer mode** — enables Android Auto testing and development capabilities.
- **Keep playing while the car shows its own screen** — the reverse camera or the car's own menus no longer pause or restart a full-screen app such as Fermata; the picture returns after a short flash of the Android Auto home screen. Off by default.
- **Return to the map when the car turns off** — when the car disappears or ends the session, the proxy presses the car's Navigation key before ending the session, so a session that ends on a full-screen app (e.g. Fermata) does not make the next connection fail. To allow this, the proxy tells Android Auto that the car has a Navigation key (and keeps that key out of the key bindings Android Auto asks of the car). On by default. Whether this is on or not, when the car disappears without saying goodbye, the proxy says goodbye to Android Auto in the car's name.
- **Keep the car connected when Android Auto restarts** — if Android Auto crashes mid-session, the proxy holds the car's connection and resumes on it once Android Auto is back (it waits up to about 8 seconds), instead of reconnecting from scratch. Always on.
- **On-screen notifications API** — allows other apps to draw overlay bitmaps on the car screen.
- **Navigation hints API** — sends turn-by-turn data (maneuver, distance, street) to apps that show it in their own UI on the car screen, without re-encoding the video. Off by default.
- **Automatic updates** — optional daily check against GitHub Releases.

## Setup

1. Install the APK from [GitHub Releases](https://github.com/AndreyPavlenko/aa-proxy-wireless/releases).
2. Pair the phone with the car over Bluetooth and turn on Wi-Fi.
3. Open the app, grant the required permissions, and check one or more cars: the proxy starts automatically when one of them connects. The Start button looks for the available one.
4. Disable wireless Android Auto in the Android Auto settings so Android Auto connects through the proxy: tap the version number 10 times to enable developer mode, open the menu, choose "Developer settings", and disable "Wireless Android Auto".
5. Start the Android Auto head unit server: in Android Auto settings, open the menu and choose "Start head unit server".
6. On the first connection, accept the prompt on the car screen if it asks whether to use this device for Android Auto.

## On-screen notifications API

Other apps can display overlays on the Android Auto head unit screen and observe proxy lifecycle events while the proxy runs.

All broadcasts use the normal permission `me.aap.aaproxy.permission.OVERLAY`, which the integrating app must declare:

```xml
<uses-permission android:name="me.aap.aaproxy.permission.OVERLAY" />
```

### Showing or hiding an overlay

- Broadcast action: `me.aap.aaproxy.action.OVERLAY` (target package `me.aap.aaproxy`).
- Extras:
  - `image` (`ByteArray`): image encoded as PNG, WebP, or JPEG, at most 4096 px per side. If absent or `null`, the current overlay is hidden.
  - `x`, `y` (`Float`, `0..1`, defaults `0.5` and `0.0`): relative position inside the visible area (`0` is left/top, `1` is right/bottom).
  - `timeout` (`Long`, ms, default `5000`, clamped to `100..60000`): how long the bitmap is shown.
- Each broadcast replaces the previous bitmap, position, and timeout.
- The timeout starts when the bitmap first appears on screen (about 0.3 s). If it does not appear within 5 s, it is dropped.
- The bitmap is drawn 1:1, scaled down if it is larger than the visible area.
- Limits: H.264 video sessions only. Keep the encoded image well under 500 KB because of the Binder limit on intent size.

```kotlin
val png = ByteArrayOutputStream().also { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
val intent =
    Intent("me.aap.aaproxy.action.OVERLAY")
        .setPackage("me.aap.aaproxy")
        .putExtra("image", png)
        .putExtra("x", 0.5f)
        .putExtra("y", 0f)
        .putExtra("timeout", 5000L)
context.sendBroadcast(intent)
```

### Session lifecycle broadcasts

The proxy sends the following broadcasts (guarded by `me.aap.aaproxy.permission.OVERLAY`) to both runtime and manifest-registered receivers:

- `me.aap.aaproxy.action.STARTED` — sent when the car's video geometry is known, and again if it changes. Extras (`Int`, in video pixels except `dpi`):
  - `width`, `height`: full video dimensions.
  - `view_x`, `view_y`, `view_width`, `view_height`: visible area inside the video frame.
  - `dpi`: effective screen density.
- `me.aap.aaproxy.action.STOPPED` — sent when the proxy stops.

### Navigation hints

With **Share navigation hints with apps** on (off by default), the proxy sends `me.aap.aaproxy.action.NAV`, guarded by the same permission, while a route is guided: on every change and at least every 5 s. It goes only to receivers registered at run time (`Context.RECEIVER_EXPORTED`), e.g. from `STARTED` to `STOPPED`. Consider the route ended also on `STOPPED` (the last `NAV` may come after it), without a broadcast for 15 s, or when `age` exceeds 15 s.

When the route or the session ends, one last broadcast has only `active` = `false`. Otherwise the extras are the following; what is unknown is absent. A car with an older Android Auto protocol (1.5) gives no `cue`, `lanes`, `then` and arrival.

| Extra | Type | Meaning |
| --- | --- | --- |
| `active` | `Boolean` | `true` |
| `age` | `Long` | ms since the navigation app's last message |
| `rerouting` | `Boolean` | the route is being recalculated: no instructions until the new one |
| `maneuver` | `Int` | the next maneuver, as `androidx.car.app.navigation.model.Maneuver.TYPE_*`; `0` if unknown |
| `exit`, `angle` | `Int` | roundabout exit number and angle in degrees |
| `road`, `cue` | `String` | the maneuver's road or the navigation app's text for it ("Toward ..."), and another such text if there is one |
| `lanes` | `IntArray` | lanes, left to right: a bit `1 << n` for each direction, and `1 << (16 + n)` for those to take; `n`: 1 straight, 2/3 slight left/right, 4/5 left/right, 6/7 sharp left/right, 8/9 U-turn left/right |
| `then` | `Int` | the maneuver after the next one |
| `meters`, `seconds` | `Int` | to the next maneuver; `seconds` may be absent right at it |
| `distance` | `String` | the same distance as the navigation app rounds it, with the unit, in the phone's language ("300 m") |
| `arrival` | `String` | arrival time at the next stop, as the navigation app shows it |
| `arrival_seconds` | `Int` | time to that arrival |

At the start of a route and after a reroute, Google Maps sends the maneuver `TYPE_DEPART` with a distance of 0 until it has the next one.

## Building from source

Prerequisites (Linux, Windows or macOS `x86_64` host; `app/build.gradle.kts` picks the matching NDK toolchain):

- JDK 17+
- Android SDK (compileSdk and NDK versions are defined in [`gradle/libs.versions.toml`](gradle/libs.versions.toml))
- Rust stable toolchain with the `aarch64-linux-android` target:
  ```bash
  rustup target add aarch64-linux-android
  ```

Create `local.properties` in the repository root with the Android Auto TLS certificates directory (containing `hu_cert.pem`, `hu_key.pem`, `md_cert.pem`, and `md_key.pem`):

```properties
sdk.dir=/path/to/android-sdk
aa.certs.dir=/path/to/certs
```

For signed release builds, also set `storeFile`, `storePassword`, `keyAlias`, and `keyPassword` in `local.properties`.

Build and test:

```bash
# Run Rust core unit tests
(cd core && cargo test --locked)

# Build the Android APK
./gradlew :app:assembleRelease
```

## Testing without a car

A session can run against Google's Desktop Head Unit (DHU) emulator on a computer instead of the car, without Bluetooth and Wi-Fi: the protocol, the patches and the overlay all work as in the car (the Bluetooth bootstrap and the car Wi-Fi are skipped).

```
Android Auto <-> proxy <-> phone 127.0.0.1:5000 --adb reverse--> PC :5000 <-> tools/dhu_relay.py <-> PC :5277 <-> DHU
```

The proxy and the DHU both connect as clients, so `tools/dhu_relay.py` pairs them.

1. Install the DHU: `sdkmanager "extras;google;auto"`.
2. Connect the phone over USB and run:
   ```bash
   adb reverse tcp:5000 tcp:5000
   python tools/dhu_relay.py
   ```
   Do not `adb forward tcp:5277`: the relay listens on port 5277 of the computer.
3. On the phone, start the Android Auto head unit server (it serves one session per start).
4. Start the DHU in its own console (it exits when its console closes), e.g. `desktop-head-unit -c config/default_720p.ini`.
5. In the app: Diagnostics → Test head unit `127.0.0.1:5000` → **Start test session**, once.

The certificates must be the real ones (as for the car): the DHU rejects the test certificates.
DHU console commands such as `day` and `night` switch the night mode sensor.

## License

This project is licensed under the GNU General Public License v2.0 only (`GPL-2.0-only`). See [`LICENSE`](LICENSE) for the full text.

Portions of the Rust proxy core (`core/`) are ported from [aa-proxy-rs](https://github.com/aa-proxy/aa-proxy-rs) (Copyright (C) Mariusz Białończyk and aa-proxy-rs contributors), licensed under `GPL-2.0-only`.
