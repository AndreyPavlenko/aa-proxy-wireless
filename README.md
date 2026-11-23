# AA Proxy Wireless

An Android port of [aa-proxy-rs](https://github.com/aa-proxy/aa-proxy-rs). Many thanks to the aa-proxy-rs developers, whose work this app is based on.

## How it differs from aa-proxy-rs

- **No intermediate device.** The proxy runs directly on the phone; no extra hardware such as a Raspberry Pi is needed.
- **Wireless only.** The app talks to the head unit wirelessly (Bluetooth and Wi-Fi), not over USB, so only head units with wireless Android Auto are supported.

## Setup

1. Pair the phone with the car over Bluetooth and turn on Wi-Fi.
2. Open the app, grant the permissions, choose your car and enable auto-start.
3. Disable wireless Android Auto for this car in the Android Auto settings, so Android Auto connects through the proxy:
   tap the version 10 times to enable the dev mode, open the menu and choose “Developer settings”
4. Start the Android Auto head unit server: Android Auto settings, then choose "Start head unit server" in the menu.

## On-screen notifications API

Other apps can show notifications on the Android Auto head unit screen while the proxy runs.

- Broadcast action: `me.aap.aaproxy.action.OVERLAY`.
- The sender must declare `<uses-permission android:name="me.aap.aaproxy.permission.OVERLAY" />` (a normal permission).
- Extras:
  - `image` (`ByteArray`): the image encoded as PNG, WebP or JPEG, at most 4096 px per side. If it is absent or null, the current overlay is hidden.
  - `x`, `y` (`Float`, 0..1, defaults 0.5 and 0.0): relative position inside the visible area. 0 is the left or top edge and 1 the right or bottom edge.
  - `timeout` (`Long`, ms, default 5000, clamped to 100..60000): how long the bitmap is shown.
- Each broadcast replaces the previous bitmap, position and timeout.
- The timeout starts when the bitmap first appears on screen, which takes about 0.3 s. If it does not appear within 5 s, it is dropped.
- The bitmap is drawn 1:1, scaled down if it is larger than the visible area.
- Limits: H.264 video sessions only. Keep the encoded image well under 500 KB, because of the Binder limit on intent size.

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
