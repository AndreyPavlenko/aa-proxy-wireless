"""Device tests: phone with the app, its DhuDriver and a running head unit server <-> FaultRelay <-> DHU."""

import json
import os
import time
import unittest
from contextlib import contextmanager
from pathlib import Path

from .device import GEARHEAD, PKG, AdbDevice, AdbError, LogcatCollector, parse_logcat
from .dhu import ROOT, DhuProcess, find_binary, find_config
from .relay import FaultRelay

CAR_PORT = 5000
TARGET = f"127.0.0.1:{CAR_PORT}"

# Nothing listens there on the phone. Not a port reversed to a closed one of the PC: adbd accepts for it.
UNREACHABLE = "127.0.0.1:1"

# Gearhead needs ~0.75 s to tear down: connecting earlier uses up the server's session
HUS_SETTLE = 2


class DhuDeviceTestSuite(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.binary = find_binary()
        if cls.binary is None:
            raise unittest.SkipTest('DHU not found: install it with sdkmanager "extras;google;auto" or set DHU_BIN')
        cls.config = find_config(cls.binary)
        cls.device = AdbDevice(os.environ.get("DHU_SERIAL"))
        try:
            cls.device.adb("get-state")
        except AdbError as e:
            raise unittest.SkipTest(f"No device: {e}")
        cls.report = Path(os.environ.get("DHU_REPORT_DIR") or ROOT / "build/dhu-report").resolve()

    def setUp(self):
        self.dir = self.report / self._testMethodName
        self.dir.mkdir(parents=True, exist_ok=True)
        self.relays = []
        self.crash_expected = False
        self.logcat = LogcatCollector(self.device, self.dir / "logcat.txt").start()
        self.addCleanup(self.finish)
        self.device.reverse(CAR_PORT, CAR_PORT)
        self.ready()

    def finish(self):
        try:
            self.device.driver("stop")
        finally:
            self.device.reverse_remove(CAR_PORT)
            self.logcat.stop()
            stats = json.dumps([r.stats() for r in self.relays], indent=2)
            (self.dir / "relay.json").write_text(stats, encoding="utf-8")
        watched = (PKG,) if self.crash_expected else (PKG, GEARHEAD)
        crashes = [c for c in parse_logcat(self.logcat.text)["crashes"] if (c["process"] or "").startswith(watched)]
        self.assertEqual([], crashes)

    def ready(self):
        """Ends the previous session, if any, and waits for the head unit server to take the next one."""
        self.assertFalse(self.device.driver("stop")["running"], "the proxy does not stop")
        time.sleep(HUS_SETTLE)
        self.assertTrue(
            self.until(self.device.is_hus_listening, 15),
            "start the head unit server in Android Auto's developer menu",
        )

    @staticmethod
    def until(reached, timeout):
        end = time.monotonic() + timeout
        while not reached():
            if time.monotonic() >= end:
                return False
            time.sleep(0.5)
        return True

    @contextmanager
    def session(self, **faults):
        """A session whose video has started."""
        with FaultRelay(car_port=CAR_PORT, **faults) as relay:
            self.relays.append(relay)
            log = self.dir / f"dhu-{len(self.relays)}.log"
            with DhuProcess(self.binary, self.config, log) as dhu:
                r = self.device.driver("watch", wait=60, start_target=TARGET, timeout_ms=30_000)
                self.assertTrue(r["started"], f"no video: {r}, DHU running: {dhu.running}")
                self.assertEqual("Running", r["final_status"])
                for key in ("width", "height", "dpi"):
                    self.assertGreater(r[key], 0, key)
                self.assertTrue(relay.wait_bytes(20_000, 500, 20), relay.stats())
                yield relay, dhu

    def assert_running(self, relay, dhu):
        self.assertTrue(dhu.running, "the DHU exited")
        self.assertEqual("Running", self.device.driver("status")["status"])
        self.assertEqual((1, 0), (relay.sessions_paired, relay.sessions_ended), relay.stats())

    def stop_cleanly(self, relay):
        r = self.device.driver("stop", timeout_ms=10_000)
        self.assertEqual(("Stopped", False), (r["status"], r["running"]))
        self.assertTrue(relay.wait_session_end(10), relay.stats())

    def test_01_clean_connect_and_projection(self):
        with self.session() as (relay, dhu):
            self.assertIsNotNone(self.device.gearhead_projection_pid())
            self.assert_running(relay, dhu)
            self.stop_cleanly(relay)

    def test_02_repeated_connect_disconnect_cycles(self):
        for cycle in range(3):
            with self.subTest(cycle=cycle):
                self.ready()
                with self.session() as (relay, _):
                    self.stop_cleanly(relay)

    def test_03_sustained_session_and_day_night(self):
        with self.session() as (relay, dhu):
            pid = self.device.gearhead_projection_pid()
            for mode in ("night", "day") * 2:
                p2d, d2p = relay.proxy_to_dhu_bytes, relay.dhu_to_proxy_bytes
                dhu.send(mode)
                time.sleep(5)
                self.assertGreater(relay.proxy_to_dhu_bytes, p2d, f"no phone data after {mode}")
                self.assertGreater(relay.dhu_to_proxy_bytes, d2p, f"no DHU data after {mode}")
            self.assert_running(relay, dhu)
            self.assertEqual(pid, self.device.gearhead_projection_pid(), "Android Auto restarted")
            self.stop_cleanly(relay)

    def test_04_overlay_injection_and_teardown(self):
        with self.session() as (relay, dhu):
            self.device.driver("overlay", timeout=3_000)
            self.assertTrue(self.logcat.wait_for("overlay: transcoding", 15), "overlay not switched in")
            self.assertTrue(self.logcat.wait_for("overlay: passing through", 20), "overlay not switched out")
            self.assert_running(relay, dhu)
            # Stopped while the transcoder is active
            self.device.driver("overlay", timeout=30_000)
            self.assertTrue(self.logcat.wait_for("overlay: transcoding", 15, count=2), "overlay not switched in again")
            self.stop_cleanly(relay)
        self.assertNotRegex(self.logcat.text, r"overlay: transcoder .*(failed|stalled)|Overlay start failed")

    def test_05_dhu_abrupt_drop_and_next_session(self):
        with self.session(drop_dhu_after_sec=15, drop_dhu_rst=True) as (relay, _):
            self.assertTrue(relay.wait_session_end(20), relay.stats())
            self.assertTrue(
                self.until(lambda: not self.device.driver("status")["running"], 20),
                "the proxy outlives the car",
            )
        self.ready()
        with self.session() as (relay, _):
            self.stop_cleanly(relay)

    def test_06_car_unreachable_error_handling(self):
        r = self.device.driver("watch", wait=60, start_target=UNREACHABLE, timeout_ms=40_000)
        self.assertFalse(r["started"])
        self.assertTrue(r["stopped"], r)
        self.assertFalse(r["running"])
        self.assertTrue(r["final_status"].startswith("Error: "), r)
        self.assertTrue(self.logcat.wait_for(r"Status: Test: connecting", 5, count=3), "not retried")
        self.assertTrue(self.device.is_hus_listening(), "the head unit server's session was used up")

    def test_07_aa_crash_resume_if_allowed(self):
        if os.environ.get("DHU_ALLOW_AA_KILL") != "1":
            self.skipTest("crashes Android Auto: set DHU_ALLOW_AA_KILL=1")
        self.crash_expected = True
        with self.session() as (relay, dhu):
            pid = self.device.gearhead_projection_pid()
            self.assertIsNotNone(pid)
            self.device.shell("am", "crash", str(pid))
            self.assertTrue(self.logcat.wait_for("Android Auto is back after", 40), "Android Auto not resumed")
            self.assertNotIn(self.device.gearhead_projection_pid(), (None, pid))
            p2d = relay.proxy_to_dhu_bytes
            self.assertTrue(relay.wait_bytes(p2d + 20_000, 0, 20), "no video after the resume")
            self.assert_running(relay, dhu)
            self.stop_cleanly(relay)

    def test_08_slow_dhu_handshake(self):
        with self.session(delay_dhu_ms=2500) as (relay, dhu):
            self.assert_running(relay, dhu)
            self.stop_cleanly(relay)

    def test_09_car_silence_timeout(self):
        with self.session(blackhole_dhu_after_sec=4) as (relay, _):
            self.assertTrue(
                self.until(lambda: not self.device.driver("status")["running"], 35),
                "proxy did not time out on silent car",
            )
            st = self.device.driver("status")
            self.assertFalse(st["running"])
            self.assertTrue(
                "no data" in st["status"] or "car" in st["status"].lower() or st["status"].startswith("Error:"),
                st,
            )
        self.ready()
        with self.session() as (relay, _):
            self.stop_cleanly(relay)

    def test_10_double_aa_crash_min_interval_if_allowed(self):
        if os.environ.get("DHU_ALLOW_AA_KILL") != "1":
            self.skipTest("crashes Android Auto: set DHU_ALLOW_AA_KILL=1")
        self.crash_expected = True
        with self.session() as (relay, dhu):
            pid1 = self.device.gearhead_projection_pid()
            self.assertIsNotNone(pid1)
            self.device.shell("am", "crash", str(pid1))
            self.assertTrue(self.logcat.wait_for("Android Auto is back after", 40), "first resume failed")
            pid2 = self.device.gearhead_projection_pid()
            self.assertNotIn(pid2, (None, pid1))
            # Second crash within 30 s MIN_INTERVAL must end the session instead of looping
            self.device.shell("am", "crash", str(pid2))
            self.assertTrue(
                self.until(lambda: not self.device.driver("status")["running"], 20),
                "proxy did not stop after second AA crash within MIN_INTERVAL",
            )
            self.assertTrue(relay.wait_session_end(15), relay.stats())

