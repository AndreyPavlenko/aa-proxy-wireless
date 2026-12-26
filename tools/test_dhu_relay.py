"""Tests of dhu_relay and of the DHU suite's relay and parsers; need neither a phone nor the DHU."""

import socket
import sys
import threading
import time
import unittest
from concurrent.futures import Future
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dhu_test.device import parse_instrumentation_output, parse_logcat  # noqa: E402
from dhu_test.relay import FaultRelay  # noqa: E402

# After dhu_test.relay, which keeps the test runner's arguments from being taken for ports
import dhu_relay  # noqa: E402

TIMEOUT = 5


def read(sock, size):
    data = b""
    while len(data) < size and (b := sock.recv(size - len(data))):
        data += b
    return data


class SocketTest(unittest.TestCase):
    def connect(self, port):
        s = socket.create_connection(("127.0.0.1", port), TIMEOUT)
        self.addCleanup(s.close)
        return s


class PairTest(SocketTest):
    def setUp(self):
        self.log = []
        self.logged = threading.Condition()
        p = patch.object(dhu_relay, "print", self.print, create=True)
        p.start()
        self.addCleanup(p.stop)
        self.listeners = {k: dhu_relay.listen(0) for k in ("proxy", "dhu")}
        for s in self.listeners.values():
            self.addCleanup(s.close)
        self.future = Future()
        # A daemon, unlike an executor's thread: pair() left waiting by a failed test must not block the exit
        threading.Thread(
            target=lambda: self.future.set_result(dhu_relay.pair(self.listeners)), daemon=True
        ).start()

    def print(self, text, **_):
        with self.logged:
            self.log.append(text)
            self.logged.notify_all()

    def join(self, key):
        """Connects one side and waits until pair() has accepted it."""
        accepted = self.count(f"{key} connected")
        s = self.connect(self.listeners[key].getsockname()[1])
        self.wait_log(f"{key} connected", accepted + 1)
        return s

    def count(self, text):
        return sum(text in x for x in self.log)

    def wait_log(self, text, count=1):
        with self.logged:
            self.assertTrue(self.logged.wait_for(lambda: self.count(text) >= count, TIMEOUT), self.log)

    def result(self):
        conn, early = self.future.result(TIMEOUT)
        for s in conn.values():
            self.addCleanup(s.close)
            s.settimeout(TIMEOUT)
        return conn, early

    def check(self, first, second):
        """What the first side sends before the second one comes is not lost."""
        clients = {first: self.join(first)}
        clients[first].sendall(b"early")
        clients[second] = self.join(second)
        conn, early = self.result()
        self.assertEqual(b"early", early[first] + read(conn[first], 5 - len(early[first])))
        self.assertEqual(b"", early[second])
        for key, c in clients.items():
            conn[key].sendall(key.encode())
            self.assertEqual(key.encode(), read(c, len(key)))

    def test_proxy_first(self):
        self.check("proxy", "dhu")

    def test_dhu_first(self):
        self.check("dhu", "proxy")

    def test_dead_peer_is_replaced(self):
        dead = self.join("dhu")
        dead.sendall(b"dead")
        dead.close()
        self.wait_log("dhu closed while waiting")
        alive = self.join("dhu")
        self.join("proxy")
        conn, early = self.result()
        self.assertEqual(b"", early["dhu"])
        conn["dhu"].sendall(b"x")
        self.assertEqual(b"x", read(alive, 1))

    def test_newer_connection_replaces_waiting_one(self):
        old = self.join("proxy")
        new = self.join("proxy")
        self.wait_log("proxy replaced")
        self.assertEqual(b"", old.recv(1))
        self.join("dhu")
        conn, _ = self.result()
        conn["proxy"].sendall(b"x")
        self.assertEqual(b"x", read(new, 1))


class PipeTest(unittest.TestCase):
    def test_forwards_and_shuts_both_down(self):
        src, relay_in = socket.socketpair()
        relay_out, dst = socket.socketpair()
        done = threading.Event()
        with src, relay_in, relay_out, dst, patch.object(dhu_relay, "print", create=True) as log:
            dst.settimeout(TIMEOUT)
            t = threading.Thread(target=dhu_relay.pipe, args=(relay_in, relay_out, "test", done), daemon=True)
            t.start()
            src.sendall(b"payload")
            self.assertEqual(b"payload", read(dst, 7))
            self.assertFalse(done.is_set())
            src.shutdown(socket.SHUT_WR)
            self.assertEqual(b"", dst.recv(1))
            t.join(TIMEOUT)
            self.assertTrue(done.is_set())
            log.assert_called_once_with("test: closed after 7 bytes", flush=True)


class FaultRelayTest(SocketTest):
    def setUp(self):
        p = patch.object(dhu_relay, "print", create=True)
        p.start()
        self.addCleanup(p.stop)

    def relay(self, **faults):
        relay = FaultRelay(0, 0, **faults).start()
        self.addCleanup(relay.stop)
        return relay

    def paired(self, relay):
        n = relay.sessions_paired
        proxy, dhu = self.connect(relay.car_port), self.connect(relay.dhu_port)
        self.assertTrue(relay._wait(lambda: relay.sessions_paired > n, TIMEOUT))
        return proxy, dhu

    def test_splices_and_counts(self):
        relay = self.relay()
        proxy, dhu = self.paired(relay)
        self.assertTrue(relay.wait_paired(0))
        self.assertFalse(relay.wait_session_end(0))
        # More than is queued at once
        video = bytes(range(256)) * 16384
        sender = threading.Thread(target=proxy.sendall, args=(video,), daemon=True)
        sender.start()
        self.assertEqual(video, read(dhu, len(video)))
        sender.join(TIMEOUT)
        dhu.sendall(b"touch")
        self.assertEqual(b"touch", read(proxy, 5))
        self.assertTrue(relay.wait_bytes(len(video), 5, TIMEOUT))
        self.assertEqual((len(video), 5), (relay.proxy_to_dhu_bytes, relay.dhu_to_proxy_bytes))
        proxy.close()
        self.assertEqual(b"", dhu.recv(1))
        self.assertTrue(relay.wait_session_end(TIMEOUT))

    def test_next_session(self):
        relay = self.relay()
        for _ in range(2):
            proxy, dhu = self.paired(relay)
            dhu.sendall(b"x")
            self.assertEqual(b"x", read(proxy, 1))
            dhu.close()
            self.assertEqual(b"", proxy.recv(1))
            self.assertTrue(relay.wait_session_end(TIMEOUT))
        self.assertEqual((2, 2), (relay.sessions_paired, relay.sessions_ended))

    def test_drop_by_reset(self):
        relay = self.relay(drop_dhu_after_sec=0.05, drop_dhu_rst=True)
        for s in self.paired(relay):
            self.assertRaises(ConnectionResetError, s.recv, 1)
        self.assertTrue(relay.wait_session_end(TIMEOUT))

    def test_drop_by_close(self):
        for s in self.paired(self.relay(drop_dhu_after_sec=0.05)):
            self.assertEqual(b"", s.recv(1))

    def test_blackhole(self):
        relay = self.relay(blackhole_dhu_after_sec=0)
        proxy, dhu = self.paired(relay)
        for src, dst in ((proxy, dhu), (dhu, proxy)):
            src.sendall(b"lost")
            dst.settimeout(0.1)
            self.assertRaises(socket.timeout, dst.recv, 1)
        self.assertEqual((0, 0), (relay.proxy_to_dhu_bytes, relay.dhu_to_proxy_bytes))
        self.assertEqual(0, relay.sessions_ended)

    def test_delay(self):
        proxy, dhu = self.paired(self.relay(delay_dhu_ms=150))
        start = time.monotonic()
        dhu.sendall(b"late")
        proxy.sendall(b"now")
        self.assertEqual(b"now", read(dhu, 3))
        self.assertEqual(b"late", read(proxy, 4))
        self.assertGreaterEqual(time.monotonic() - start, 0.15)

    def test_refuse_car(self):
        relay = self.relay(refuse_car=True)
        self.assertRaises(ConnectionResetError, self.connect(relay.car_port).recv, 1)
        self.assertFalse(relay.wait_paired(0))

    def test_stop(self):
        waiting, paired = self.relay(), self.relay()
        proxy, _ = self.paired(paired)
        for relay in (waiting, paired):
            thread = relay._thread
            relay.stop()
            self.assertFalse(thread.is_alive())
        self.assertEqual(b"", proxy.recv(1))


class ParseLogcatTest(unittest.TestCase):
    def test_statuses_and_core(self):
        r = parse_logcat(
            "--------- beginning of main\n"
            "12-26 03:10:25.123  1234  1250 I AaProxy : Status: Test: connecting to 127.0.0.1:5000\n"
            "12-26 03:10:25.200  1234  1250 I AaProxy : Screen 1280x720, view 0,0 1280x720, dpi 160\n"
            "12-26 03:10:25.300  1234  1250 I AaProxyCore: overlay: video channel Some(3)\n"
            "12-26 03:10:26.000  1234  1250 I AaProxy : Status: Running\n"
            "12-26 03:10:26.000  1234  1250 I Other   : Status: ignored\n"
        )
        self.assertEqual(["Test: connecting to 127.0.0.1:5000", "Running"], r["statuses"])
        self.assertEqual(["overlay: video channel Some(3)"], r["core"])
        self.assertEqual([], r["crashes"])

    def test_java_crashes_interleaved(self):
        r = parse_logcat(
            "12-26 03:10:25.123 10 10 E AndroidRuntime: FATAL EXCEPTION: main\n"
            "12-26 03:10:25.123 20 21 E AndroidRuntime: FATAL EXCEPTION: worker\n"
            "12-26 03:10:25.123 10 10 E AndroidRuntime: Process: me.aap.aaproxy, PID: 10\n"
            "12-26 03:10:25.123 20 21 E AndroidRuntime: Process: a.b:projection, PID: 20\n"
            "12-26 03:10:25.123 10 10 E AndroidRuntime: java.lang.Error: one\n"
            "12-26 03:10:25.123 20 21 E AndroidRuntime: java.lang.Error: two\n"
            "12-26 03:10:25.123 10 10 E AndroidRuntime: \tat a.b.C(D.java:1)\n"
        )
        self.assertEqual(
            [
                {"pid": 10, "process": "me.aap.aaproxy", "reason": "java.lang.Error: one"},
                {"pid": 20, "process": "a.b:projection", "reason": "java.lang.Error: two"},
            ],
            r["crashes"],
        )

    def test_native_crash(self):
        r = parse_logcat(
            "12-26 03:10:25.123 99 99 F DEBUG   : pid: 10, tid: 12, name: session  >>> me.aap.aaproxy <<<\n"
            "12-26 03:10:25.123 99 99 F DEBUG   : signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x0\n"
        )
        reason = "signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x0"
        self.assertEqual([{"pid": 10, "process": "me.aap.aaproxy", "reason": reason}], r["crashes"])

    def test_empty(self):
        self.assertEqual({"statuses": [], "core": [], "crashes": []}, parse_logcat(""))


class ParseInstrumentationTest(unittest.TestCase):
    def test_result(self):
        r = parse_instrumentation_output(
            "INSTRUMENTATION_RESULT: status=Error: a=b\n"
            "second line\n"
            "INSTRUMENTATION_RESULT: running=false\n"
            'INSTRUMENTATION_RESULT: statuses=["Running","Stopped"]\n'
            "INSTRUMENTATION_CODE: -1\n"
        )
        self.assertEqual(
            {"status": "Error: a=b\nsecond line", "running": "false", "statuses": '["Running","Stopped"]'},
            r["results"],
        )
        self.assertEqual((-1, None), (r["code"], r["error"]))

    def test_driver_error(self):
        r = parse_instrumentation_output("INSTRUMENTATION_RESULT: error=bad cmd\nINSTRUMENTATION_CODE: 0\n")
        self.assertEqual((0, "bad cmd"), (r["code"], r["error"]))

    def test_process_crash(self):
        r = parse_instrumentation_output(
            "INSTRUMENTATION_RESULT: shortMsg=Process crashed.\nINSTRUMENTATION_CODE: 0\n"
        )
        self.assertEqual("Process crashed.", r["error"])

    def test_not_installed(self):
        r = parse_instrumentation_output(
            "INSTRUMENTATION_STATUS: Error=Unable to find instrumentation info for: ComponentInfo{a/b}\n"
            "INSTRUMENTATION_STATUS_CODE: -1\n"
            "INSTRUMENTATION_FAILED: a/b\n"
        )
        self.assertIsNone(r["code"])
        self.assertIn("Unable to find instrumentation info", r["error"])

    def test_empty(self):
        self.assertEqual({"results": {}, "code": None, "error": None}, parse_instrumentation_output(""))


if __name__ == "__main__":
    unittest.main()
