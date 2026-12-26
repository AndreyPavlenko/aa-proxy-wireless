"""The phone over adb: port reversal, logcat and the DhuDriver instrumentation."""

import json
import re
import shlex
import subprocess
import time
from pathlib import Path

PKG = "me.aap.aaproxy"
RUNNER = f"{PKG}.test/{PKG}.DhuDriver"
GEARHEAD = "com.google.android.projection.gearhead"
HUS_PORT = 5277
RESULT_OK = -1

_LOG_LINE = re.compile(r"^\S+ \S+\s+(\d+)\s+\d+ [VDIWEF] (.*?)\s*: (.*)$")
_JAVA_PROCESS = re.compile(r"Process: (.+?), PID: \d+")
_NATIVE_PROCESS = re.compile(r"pid: (\d+), tid: .*>>> (.+?) <<<")


def parse_logcat(text):
    """Extracts from `logcat -v threadtime` the proxy's statuses, the core's messages and the crashes of any process."""
    statuses, core, crashes = [], [], []
    java, native = {}, None
    for line in text.splitlines():
        if not (m := _LOG_LINE.match(line)):
            continue
        pid, tag, msg = int(m[1]), m[2], m[3]
        if tag == "AaProxy":
            if msg.startswith("Status: "):
                statuses.append(msg.removeprefix("Status: "))
        elif tag == "AaProxyCore":
            core.append(msg)
        elif tag == "AndroidRuntime":
            if msg.startswith("FATAL EXCEPTION"):
                java[pid] = {"pid": pid, "process": None, "reason": msg}
                crashes.append(java[pid])
            elif pid in java:
                if p := _JAVA_PROCESS.match(msg):
                    java[pid]["process"] = p[1]
                else:  # The exception; its stack trace follows
                    java.pop(pid)["reason"] = msg
        elif tag == "DEBUG":
            if p := _NATIVE_PROCESS.match(msg):
                native = {"pid": int(p[1]), "process": p[2], "reason": "native crash"}
                crashes.append(native)
            elif native and msg.startswith("signal "):
                native["reason"], native = msg, None
    return {"statuses": statuses, "core": core, "crashes": crashes}


def parse_instrumentation_output(text):
    """Parses `am instrument -w -r`: the result bundle (strings), the result code and the failure, if any."""
    results, code, errors, key = {}, None, [], None
    for line in text.splitlines():
        kind, sep, rest = line.partition(": ")
        if not (sep and kind.startswith("INSTRUMENTATION_")):
            if key:  # A value of several lines
                results[key] += "\n" + line
            elif "Exception" in line or line.startswith("Error"):
                errors.append(line.strip())
            continue
        key = None
        if kind == "INSTRUMENTATION_RESULT":
            key, _, value = rest.partition("=")
            results[key] = value
        elif kind == "INSTRUMENTATION_CODE":
            code = int(rest)
        elif kind in ("INSTRUMENTATION_FAILED", "INSTRUMENTATION_ABORTED") or rest.startswith("Error="):
            errors.append(rest.removeprefix("Error="))
    errors += [results[k] for k in ("error", "shortMsg", "longMsg") if k in results]
    return {"results": results, "code": code, "error": "; ".join(errors) or None}


def _decode(value):
    """Booleans, numbers and lists are JSON; anything else is a plain string."""
    try:
        return json.loads(value)
    except ValueError:
        return value


class AdbError(RuntimeError):
    pass


class AdbDevice:
    def __init__(self, serial=None):
        self._adb = ["adb", *(["-s", serial] if serial else [])]

    def adb(self, *args, timeout=15, check=True):
        try:
            r = subprocess.run(
                [*self._adb, *args], capture_output=True, encoding="utf-8", errors="replace", timeout=timeout
            )
        except (OSError, subprocess.TimeoutExpired) as e:
            raise AdbError(str(e)) from e
        if check and r.returncode:
            raise AdbError(f"adb {shlex.join(args)}: {(r.stderr or r.stdout).strip()}")
        return r.stdout

    def shell(self, *args, **kwargs):
        return self.adb("shell", shlex.join(args), **kwargs)

    def popen_shell(self, *args, **kwargs):
        return subprocess.Popen([*self._adb, "shell", shlex.join(args)], **kwargs)

    def reverse(self, device_port, host_port):
        self.adb("reverse", f"tcp:{device_port}", f"tcp:{host_port}")

    def reverse_remove(self, device_port):
        self.adb("reverse", "--remove", f"tcp:{device_port}", check=False)

    def is_hus_listening(self):
        """Looks at the sockets instead of connecting: a connection uses up the server's single session."""
        sockets = self.shell("cat", "/proc/net/tcp", "/proc/net/tcp6", check=False)
        return re.search(rf":{HUS_PORT:04X} [0-9A-F]+:0000 0A ", sockets) is not None

    def gearhead_projection_pid(self):
        pids = self.shell("pidof", f"{GEARHEAD}:projection", check=False).split()
        return int(pids[0]) if pids else None

    def driver(self, cmd, wait=30, **params):
        """Runs a DhuDriver command within `wait` seconds and returns its result bundle."""
        # --no-restart needs a running process. The launcher's intent brings an existing task to the front.
        self.shell(
            *("am", "start", "-W", "-a", "android.intent.action.MAIN", "-c", "android.intent.category.LAUNCHER"),
            *("-n", f"{PKG}/.MainActivity"),
        )
        extras = [
            a
            for k, v in {"cmd": cmd, **params}.items()
            for a in ("-e", k, str(v).lower() if isinstance(v, bool) else str(v))
        ]
        text = self.shell(
            "am", "instrument", "-w", "-r", "--no-restart", *extras, RUNNER, timeout=wait, check=False
        )
        out = parse_instrumentation_output(text)
        if out["error"] or out["code"] != RESULT_OK:
            raise AdbError(f"driver {cmd}: {out['error'] or text.strip() or 'no output'}")
        return {k: _decode(v) for k, v in out["results"].items()}


class LogcatCollector:
    """Saves the proxy's log and all crashes from now on to a file."""

    def __init__(self, device, path):
        self._device, self.path = device, Path(path)
        self._proc = None

    @property
    def text(self):
        return self.path.read_text(encoding="utf-8", errors="replace")

    def start(self):
        sec, _, nanos = self._device.shell("date", "+%s.%N").strip().partition(".")
        with self.path.open("wb") as out:
            self._proc = self._device.popen_shell(
                *("logcat", "-v", "threadtime", "-T", f"{sec}.{nanos[:3]}", "-b", "main,system,crash"),
                *("AaProxy:V", "AaProxyCore:V", "AndroidRuntime:E", "DEBUG:V", "*:S"),
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=subprocess.STDOUT,
            )
        return self

    def wait_for(self, pattern, timeout, count=1):
        """Waits until `pattern` has occurred `count` times since the start."""
        end = time.monotonic() + timeout
        while len(re.findall(pattern, self.text)) < count:
            if time.monotonic() >= end:
                return False
            time.sleep(0.2)
        return True

    def stop(self):
        if self._proc is None:
            return
        time.sleep(0.5)  # The last lines are still on their way
        self._proc.terminate()
        self._proc.wait(5)
        self._proc = None
