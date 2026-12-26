"""dhu_relay with byte counters and fault injection, run in a background thread."""

import os
import select
import socket
import struct
import sys
import threading
import time
from collections import deque
from unittest.mock import patch

# dhu_relay parses its ports from sys.argv at import
with patch.object(sys, "argv", sys.argv[:1]):
    from dhu_relay import listen, pair

POLL = 0.05
CHUNK = 65536
MAX_QUEUED = 1 << 20
RESET = struct.pack("hh" if os.name == "nt" else "ii", 1, 0)


class _Pipe:
    def __init__(self, src, dst, counter, delay, early):
        self.src, self.dst, self.counter, self.delay = src, dst, counter, delay
        self.queue, self.queued, self.eof = deque(), 0, False
        if early:
            self.put(early)

    def put(self, data):
        self.queue.append((time.monotonic() + self.delay, memoryview(data)))
        self.queued += len(data)

    def due(self, now):
        return bool(self.queue) and self.queue[0][0] <= now

    def recv(self):
        """Returns the bytes received, None if there are none yet; sets eof."""
        try:
            data = self.src.recv(CHUNK)
        except BlockingIOError:
            return None
        self.eof = not data
        return data

    def send(self):
        at, data = self.queue[0]
        try:
            n = self.dst.send(data)
        except BlockingIOError:
            return 0
        if n == len(data):
            self.queue.popleft()
        else:
            self.queue[0] = at, data[n:]
        self.queued -= n
        return n


class FaultRelay:
    """Pairs the proxy with the DHU like dhu_relay, one session after another; port 0 picks a free one.

    delay_dhu_ms: latency of the DHU -> proxy direction.
    drop_dhu_after_sec: closes the session this long after pairing; with drop_dhu_rst by RST instead of FIN.
    blackhole_dhu_after_sec: from then on both directions are read and discarded, the sockets stay open.
    refuse_car: resets every proxy connection at once, the DHU is never paired.
    """

    def __init__(
        self,
        car_port=5000,
        dhu_port=5277,
        *,
        delay_dhu_ms=0,
        drop_dhu_after_sec=None,
        drop_dhu_rst=False,
        blackhole_dhu_after_sec=None,
        refuse_car=False,
    ):
        self.car_port, self.dhu_port = car_port, dhu_port
        self.delay_dhu_ms = delay_dhu_ms
        self.drop_dhu_after_sec = drop_dhu_after_sec
        self.drop_dhu_rst = drop_dhu_rst
        self.blackhole_dhu_after_sec = blackhole_dhu_after_sec
        self.refuse_car = refuse_car
        self.proxy_to_dhu_bytes = self.dhu_to_proxy_bytes = 0
        self.sessions_paired = self.sessions_ended = 0
        self.events = []
        self._changed = threading.Condition()
        self._stopping = threading.Event()
        self._listeners = {}
        self._thread = None
        self._t0 = time.monotonic()

    def __enter__(self):
        return self.start()

    def __exit__(self, *_):
        self.stop()

    def start(self):
        try:
            for key, port in (("proxy", self.car_port), ("dhu", self.dhu_port)):
                self._listeners[key] = listen(port)
        except OSError:
            self._close_listeners()
            raise
        self.car_port, self.dhu_port = (s.getsockname()[1] for s in self._listeners.values())
        self._thread = threading.Thread(target=self._run, name="fault-relay", daemon=True)
        self._thread.start()
        return self

    def stop(self):
        if self._thread is None:
            return
        self._stopping.set()
        # pair() and accept() block without a timeout: a connection to each port wakes them, open until they return
        wake = []
        for port in (self.car_port, self.dhu_port):
            try:
                wake.append(socket.create_connection(("127.0.0.1", port), 1))
            except OSError:
                pass
        self._thread.join(5)
        for s in wake:
            s.close()
        self._close_listeners()
        self._thread = None

    def wait_paired(self, timeout):
        return self._wait(lambda: self.sessions_paired > 0, timeout)

    def wait_bytes(self, p2d, d2p, timeout):
        """Waits until the totals reach p2d (proxy -> DHU) and d2p (DHU -> proxy)."""
        return self._wait(lambda: self.proxy_to_dhu_bytes >= p2d and self.dhu_to_proxy_bytes >= d2p, timeout)

    def wait_session_end(self, timeout):
        return self._wait(lambda: 0 < self.sessions_paired == self.sessions_ended, timeout)

    def stats(self):
        keys = ("proxy_to_dhu_bytes", "dhu_to_proxy_bytes", "sessions_paired", "sessions_ended")
        with self._changed:
            return {k: getattr(self, k) for k in keys} | {"events": list(self.events)}

    def _wait(self, reached, timeout):
        with self._changed:
            return self._changed.wait_for(reached, timeout)

    def _event(self, text, counter=None):
        with self._changed:
            self.events.append((round(time.monotonic() - self._t0, 3), text))
            if counter:
                setattr(self, counter, getattr(self, counter) + 1)
            self._changed.notify_all()

    def _close_listeners(self):
        for s in self._listeners.values():
            s.close()
        self._listeners.clear()

    def _run(self):
        while not self._stopping.is_set():
            if self.refuse_car:
                car, _ = self._listeners["proxy"].accept()
                self._close(car, rst=True)
                if not self._stopping.is_set():
                    self._event("car refused")
                continue
            got, early = pair(self._listeners)
            proxy, dhu = got["proxy"], got["dhu"]
            if self._stopping.is_set():
                self._close(proxy, dhu)
                return
            self._event("paired", "sessions_paired")
            rst, cause = False, "closed"
            try:
                rst, cause = self._splice(proxy, dhu, early)
            except OSError as e:
                cause = str(e)
            finally:
                self._close(proxy, dhu, rst=rst)
                self._event(f"session ended: {cause}", "sessions_ended")

    @staticmethod
    def _close(*socks, rst=False):
        for s in socks:
            try:
                if rst:
                    s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, RESET)
                else:
                    s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            s.close()

    def _splice(self, proxy, dhu, early):
        """Relays until either side closes, a drop is due or stop(); returns whether to reset and the cause."""
        start = time.monotonic()
        never = float("inf")
        drop = never if self.drop_dhu_after_sec is None else start + self.drop_dhu_after_sec
        blackhole = never if self.blackhole_dhu_after_sec is None else start + self.blackhole_dhu_after_sec
        discard = False
        for s in (proxy, dhu):
            s.setblocking(False)
        pipes = (
            _Pipe(proxy, dhu, "proxy_to_dhu_bytes", 0, early["proxy"]),
            _Pipe(dhu, proxy, "dhu_to_proxy_bytes", self.delay_dhu_ms / 1000, early["dhu"]),
        )
        while not self._stopping.is_set():
            now = time.monotonic()
            if now >= drop:
                return self.drop_dhu_rst, "dropped"
            if now >= blackhole and not discard:
                discard = True
                for x in pipes:
                    x.queue.clear()
                    x.queued = 0
                self._event("blackhole")
            if all(x.eof for x in pipes) or not discard and any(x.eof and not x.queue for x in pipes):
                return False, "closed by " + " and ".join(
                    name for name, x in zip(("proxy", "DHU"), pipes) if x.eof
                )
            wake = min([now + POLL, drop, *(x.queue[0][0] for x in pipes if x.queue and not x.due(now))])
            readable, writable, _ = select.select(
                [x.src for x in pipes if not x.eof and x.queued < MAX_QUEUED],
                [x.dst for x in pipes if x.due(now)],
                [],
                max(0, wake - now),
            )
            for x in pipes:
                if x.dst in writable:
                    n = x.send()
                    with self._changed:
                        setattr(self, x.counter, getattr(self, x.counter) + n)
                        self._changed.notify_all()
                if x.src in readable:
                    data = x.recv()
                    if data and not discard:
                        x.put(data)
        return False, "relay stopped"
