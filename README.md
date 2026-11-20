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
