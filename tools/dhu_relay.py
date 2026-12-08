"""Relay between the proxy's car side and the Desktop Head Unit emulator, for test sessions without a car.

The proxy (Diagnostics -> Start test session, 127.0.0.1:5000) and the DHU (adb mode) both connect as clients:
  phone 127.0.0.1:5000 --adb reverse--> PC :5000  <=>  this relay  <=>  PC :5277 <-- desktop-head-unit.exe
Setup: adb reverse tcp:5000 tcp:5000; no "adb forward tcp:5277" (this relay owns PC port 5277).
Pairs one connection from each side and splices them; repeats for the next session.
"""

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


def closed(s):
    """True if the peer has closed `s` (EOF or reset); pending data counts as open."""
    s.setblocking(False)
    try:
        return s.recv(1, socket.MSG_PEEK) == b""
    except BlockingIOError:
        return False
    except OSError:
        return True
    finally:
        s.setblocking(True)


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
        print(f"{name}: {e}", flush=True)
    finally:
        print(f"{name}: closed after {total} bytes", flush=True)
        for s in (src, dst):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        done.set()


def main():
    proxy_l, dhu_l = listen(CAR_PORT), listen(DHU_PORT)
    print(f"relay: proxy on :{CAR_PORT}, DHU on :{DHU_PORT}", flush=True)
    while True:
        # Either side may come first; both must be paired before bytes flow
        got = {}

        def accept(l, key):
            got[key], addr = l.accept()
            got[key].setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            print(f"relay: {key} connected from {addr}", flush=True)

        t = [threading.Thread(target=accept, args=a) for a in ((proxy_l, "proxy"), (dhu_l, "dhu"))]
        for x in t:
            x.start()
        for x in t:
            x.join()
        # A side that already hung up while waiting for its pair (e.g. a timed-out proxy session): take the next one
        for key, l in (("proxy", proxy_l), ("dhu", dhu_l)):
            while closed(got[key]):
                print(f"relay: {key} already closed, waiting for a new one", flush=True)
                got[key].close()
                accept(l, key)
        done = threading.Event()
        p, d = got["proxy"], got["dhu"]
        threading.Thread(target=pipe, args=(p, d, "proxy->dhu", done), daemon=True).start()
        threading.Thread(target=pipe, args=(d, p, "dhu->proxy", done), daemon=True).start()
        done.wait()
        for s in (p, d):
            s.close()
        print("relay: session ended, waiting for the next one", flush=True)


if __name__ == "__main__":
    main()
