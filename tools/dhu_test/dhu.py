"""The Desktop Head Unit as a headless child process."""

import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_PORT = 5277


def _sdk_dirs():
    if home := os.environ.get("ANDROID_HOME"):
        yield Path(home)
    props = ROOT / "local.properties"
    if props.is_file():
        if m := re.search(r"^\s*sdk\.dir\s*[=:]\s*(.+?)\s*$", props.read_text(encoding="utf-8"), re.M):
            # Backslashes escape in .properties: C\:\\Android
            yield Path(re.sub(r"\\(.)", r"\1", m[1]))


def _existing(path):
    p = Path(path).expanduser().resolve()
    if not p.is_file():
        raise FileNotFoundError(f"{p} does not exist")
    return p


def find_binary():
    """$DHU_BIN, else the DHU of the SDK in $ANDROID_HOME or local.properties; None if not installed."""
    if env := os.environ.get("DHU_BIN"):
        return _existing(env)
    name = "desktop-head-unit" + (".exe" if os.name == "nt" else "")
    paths = (sdk / "extras/google/auto" / name for sdk in _sdk_dirs())
    return next((p for p in paths if p.is_file()), None)


def find_config(binary):
    """$DHU_CONFIG, else the DHU's own 720p one; None leaves the choice to the DHU."""
    if env := os.environ.get("DHU_CONFIG"):
        return _existing(env)
    config = binary.parent / "config/default_720p.ini"
    return config if config.is_file() else None


class DhuProcess:
    def __init__(self, binary, config, log_path, port=DEFAULT_PORT):
        self.log_path = Path(log_path)
        self._cmd = [str(binary), "--headless"]
        if config:
            self._cmd += ["-c", str(config)]
        if port != DEFAULT_PORT:
            self._cmd += ["-a", str(port)]
        self._proc = None

    def __enter__(self):
        return self.start()

    def __exit__(self, *_):
        self.stop()

    @property
    def running(self):
        return self._proc is not None and self._proc.poll() is None

    @property
    def log(self):
        return self.log_path.read_text(encoding="utf-8", errors="replace")

    def start(self):
        with self.log_path.open("wb") as log:
            # stdin stays open: the DHU exits when its console closes
            self._proc = subprocess.Popen(
                self._cmd,
                cwd=Path(self._cmd[0]).parent,
                stdin=subprocess.PIPE,
                stdout=log,
                stderr=subprocess.STDOUT,
            )
        return self

    def send(self, command):
        self._proc.stdin.write(f"{command}\n".encode())
        self._proc.stdin.flush()

    def stop(self, timeout=5):
        if self._proc is None:
            return
        try:
            self.send("quit")
        except OSError:
            pass  # Already exited
        for end in (lambda: None, self._proc.terminate, self._proc.kill):
            end()
            try:
                self._proc.wait(timeout)
                break
            except subprocess.TimeoutExpired:
                continue
        try:
            self._proc.stdin.close()
        except OSError:
            pass
        self._proc = None
