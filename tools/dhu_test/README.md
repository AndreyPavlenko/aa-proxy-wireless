# DHU device tests

End-to-end tests of the app on a real phone against Google's Desktop Head Unit (DHU), driven from the computer.
Python 3.9+ and `adb` in `PATH`; no other dependencies.

```
Android Auto <-> app <-> phone :5000 --adb reverse--> PC :5000 <-> FaultRelay <-> PC :5277 <-> headless DHU
```

## Setup

1. Install the DHU: `sdkmanager "extras;google;auto"`. It is looked up in `$ANDROID_HOME`, then in `sdk.dir` of `local.properties`.
2. Build with the real certificates (see the main README) and install the app and its test driver:
   ```bash
   ./gradlew :app:installDebug :app:installDebugAndroidTest
   ```
   The driver needs `testInstrumentationRunner = "me.aap.aaproxy.DhuDriver"` in `defaultConfig` of `app/build.gradle.kts`:
   Gradle replaces the runner name of the test manifest with it.
3. Open the app once and grant its permissions.
4. Keep the phone unlocked and connected over USB, and start the Android Auto head unit server.
5. Free ports 5000 and 5277 of the computer: no `tools/dhu_relay.py`, no `adb forward tcp:5277`.

## Run

```bash
python3 tools/dhu_test/run.py
python3 tools/dhu_test/run.py --serial SERIAL -k overlay
python3 tools/dhu_test/run.py --allow-aa-kill   # also crashes Android Auto to test the resume
```

| Option | Variable | Default |
| --- | --- | --- |
| `--serial` | `DHU_SERIAL` | the only device |
| `--dhu-bin` | `DHU_BIN` | from the SDK |
| `--config` | `DHU_CONFIG` | `config/default_720p.ini` of the DHU |
| `--report-dir` | `DHU_REPORT_DIR` | `build/dhu-report` |
| `--allow-aa-kill` | `DHU_ALLOW_AA_KILL=1` | off |

The report directory gets `logcat.txt`, `dhu-N.log` and `relay.json` per test.

If a test reports that the head unit server is not listening, start it again in Android Auto and rerun.

The relay and the parsers have their own tests, which need neither a phone nor the DHU:

```bash
python3 tools/test_dhu_relay.py
```
