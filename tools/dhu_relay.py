"""Relay between the proxy's car side and the Desktop Head Unit emulator, for test sessions without a car.

The proxy (Diagnostics -> Start test session, 127.0.0.1:5000) and the DHU (adb mode) both connect as clients:
  phone 127.0.0.1:5000 --adb reverse--> PC :5000  <=>  this relay  <=>  PC :5277 <-- desktop-head-unit.exe
Setup: adb reverse tcp:5000 tcp:5000; no "adb forward tcp:5277" (this relay owns PC port 5277).
Pairs one connection from each side and splices them; repeats for the next session.
"""

import select
import socket
import sys
import threading

CAR_PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 5000
DHU_PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 5277


def listen(port):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(1)
    return s


def pair(listeners):
    """Accepts one live connection on each listener; returns them with the bytes each sent while waiting.

    Waiting connections are read into a buffer, not peeked: a side that sent data and then hung up (e.g. a DHU that
    exited after its version request) is seen as closed and replaced by the next one, so a dead side is never paired.
    """
    conn, buf = {}, {}
    while len(conn) < len(listeners):
        ready, _, _ = select.select(list(listeners.values()) + list(conn.values()), [], [])
        for s in ready:
            key = next((k for k, l in listeners.items() if l is s), None)
            if key is not None:
                c, addr = s.accept()
                c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                print(f"relay: {key} connected from {addr}", flush=True)
                if key in conn:
                    print(f"relay: {key} replaced by a newer connection", flush=True)
                    conn[key].close()
                conn[key], buf[key] = c, b""
                continue
            key = next((k for k, c in conn.items() if c is s), None)
            if key is None:  # closed or replaced earlier in this pass
                continue
            try:
                b = s.recv(65536)
            except OSError:
                b = b""
            if b:
                buf[key] += b
            else:
                print(f"relay: {key} closed while waiting for its pair, waiting for a new one", flush=True)
                s.close()
                del conn[key], buf[key]
    return conn, buf


def pipe(src, dst, name, done):
    total = 0
    try:
        while True:
            b = src.recv(65536)
            if not b:
                break
            total += len(b)
            dst.sendall(b)
    except OSError as e:
        # Once the other pipe has shut the sockets down, the error is that shutdown (WinError 10058), not a failure
        if not done.is_set():
            print(f"{name}: {e}", flush=True)
    finally:
        print(f"{name}: closed after {total} bytes", flush=True)
        first = not done.is_set()
        done.set()
        if first:
            for s in (src, dst):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass


def main():
    proxy_l, dhu_l = listen(CAR_PORT), listen(DHU_PORT)
    print(f"relay: proxy on :{CAR_PORT}, DHU on :{DHU_PORT}", flush=True)
    while True:
        # Either side may come first; both must be paired before bytes flow
        got, early = pair({"proxy": proxy_l, "dhu": dhu_l})
        p, d = got["proxy"], got["dhu"]
        try:
            d.sendall(early["proxy"])
            p.sendall(early["dhu"])
        except OSError as e:
            print(f"relay: {e}", flush=True)
        done = threading.Event()
        pipes = [
            threading.Thread(target=pipe, args=(p, d, "proxy->dhu", done), daemon=True),
            threading.Thread(target=pipe, args=(d, p, "dhu->proxy", done), daemon=True),
        ]
        for x in pipes:
            x.start()
        # The first pipe to end shuts both sockets down, which ends the other; close only after both (no WinError 10038)
        for x in pipes:
            x.join()
        for s in (p, d):
            s.close()
        print("relay: session ended, waiting for the next one", flush=True)


if __name__ == "__main__":
    main()
