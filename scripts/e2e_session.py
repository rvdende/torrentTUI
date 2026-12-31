#!/usr/bin/env python3
"""End-to-end check for session ownership: the lock, the control channel and
the background session.

These paths are why `torrenttui` cannot corrupt its own state, and almost none
of them are reachable from a unit test — they need two real processes racing
for one lock. They are also the paths most likely to break *per platform*:
`flock` is advisory on unix and `LockFileEx` is mandatory on Windows, and the
detach hand-off depends on which of two processes owns a file.

The session checks deliberately use no pty, so they run unchanged on Linux, macOS
and Windows in CI. The MCP checks need one, for the bug they exist for: an MCP
server sharing the window's terminal and eating its key presses. They are skipped
on Windows. Pressing Ctrl+D and closing a terminal window is still a manual step,
documented in CONTRIBUTING.md.

Usage:  python3 scripts/e2e_session.py path/to/torrenttui
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time

MAGNET = "magnet:?xt=urn:btih:" + "a" * 40 + "&dn=E2E"
failures = []


def check(name, ok, detail=""):
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail else ""))
    if not ok:
        failures.append(name)


class McpClient:
    """The least of an MCP client: `torrenttui --mcp`, spoken to over stdio."""

    def __init__(self, binary, env, *args):
        self.process = subprocess.Popen(
            [binary, "--mcp", *args], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE
        )
        # A server that never answers must fail the run, not hang it.
        self.watchdog = threading.Timer(60, self.process.kill)
        self.watchdog.start()
        self.last_id = 0
        client = {"name": "e2e", "version": "0"}
        self.request(
            "initialize",
            {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client},
        )
        self.send({"method": "notifications/initialized"})

    def send(self, message):
        line = json.dumps({"jsonrpc": "2.0", **message}) + "\n"
        self.process.stdin.write(line.encode())
        self.process.stdin.flush()

    def request(self, method, params):
        self.last_id += 1
        self.send({"id": self.last_id, "method": method, "params": params})
        while True:
            # Anything but JSON on stdout breaks a real client, so it raises here.
            message = json.loads(self.process.stdout.readline())
            if message.get("id") == self.last_id:
                return message["result"]

    def call(self, tool, **arguments):
        result = self.request("tools/call", {"name": tool, "arguments": arguments})
        return not result.get("isError"), result["content"][0]["text"]

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=30)
        self.watchdog.cancel()


class Window:
    """The TUI on a pty."""

    def __init__(self, binary, env, *args):
        import fcntl
        import pty
        import struct
        import termios

        self.output = b""
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.execve(binary, [binary, *args], dict(env, TERM="xterm-256color"))
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 140, 0, 0))
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        try:
            while chunk := os.read(self.fd, 65536):
                self.output += chunk
        except OSError:
            pass  # How Linux reports that the other end is gone.

    def press(self, key, expect, timeout=3):
        """Press a key; whether `expect` is drawn in answer."""
        seen = len(self.output)
        os.write(self.fd, key)
        deadline = time.time() + timeout
        while time.time() < deadline:
            if expect in self.output[seen:]:
                return True
            time.sleep(0.02)
        return False

    def kill(self):
        import signal

        os.kill(self.pid, signal.SIGKILL)
        os.waitpid(self.pid, 0)


def check_mcp(binary, env, home, status):
    """MCP next to a window, and with nothing running at all."""
    offline = ["-d", os.path.join(home, "dl"), "-c", "network.enable_dht=false"]

    def wait_for(text, timeout=30):
        deadline = time.time() + timeout
        while text not in status() and time.time() < deadline:
            time.sleep(0.2)
        return text in status()

    window = Window(binary, env, *offline)
    client = None
    try:
        check("a window starts", wait_for("running as a window"), status())
        client = McpClient(binary, env, *offline)
        ok, out = client.call("list_torrents")
        check("MCP reaches the open window", ok and out == "[]", out)

        # The regression: a server on the window's own stdin took most keys.
        opened = 0
        for _ in range(10):
            opened += window.press(b"a", b"agnet")
            os.write(window.fd, b"\x1b")
            client.call("list_torrents")
        check("the window gets every key while MCP is in use", opened == 10, f"{opened}/10")
        check("the window is still the only session", f"pid {window.pid}," in status(), status())

        ok, out = client.call("add_torrent", source="not a torrent")
        check("a bad source is an error, not an add", not ok, out)
        ok, out = client.call("pause_torrent", id=999)
        check("so is a torrent that does not exist", not ok, out)
    finally:
        window.kill()

    try:
        if client is None:
            return
        ok, out = client.call("list_torrents")
        check("MCP works on with the window gone", ok, out)
        check("in a background session", "background session" in status(), status())
        client.close()
        check("which ends with the client", wait_for("No TorrentTUI"), status())
    finally:
        if client is not None and client.process.poll() is None:
            client.process.kill()


def main():
    if len(sys.argv) < 2:
        sys.exit("usage: e2e_session.py <path-to-torrenttui>")
    binary = os.path.abspath(sys.argv[1])
    home = tempfile.mkdtemp(prefix="torrenttui-e2e-")
    downloads = os.path.join(home, "dl")
    os.makedirs(downloads, exist_ok=True)

    # An isolated HOME/APPDATA keeps this off the developer's real session.
    env = dict(os.environ, HOME=home, APPDATA=home, XDG_CONFIG_HOME=home)

    def run(*args, timeout=60):
        p = subprocess.run(
            [binary, *args], env=env, capture_output=True, text=True, timeout=timeout
        )
        return p.returncode, (p.stdout + p.stderr).strip()

    daemon = None
    try:
        rc, out = run("--status")
        check("status on a fresh machine reports nothing", rc == 0 and "No TorrentTUI" in out, out)
        # The #44 rule: a read-only query must not create a config directory or
        # write a log line on a machine that has never run the app.
        check("status created nothing", os.listdir(home) == ["dl"], str(os.listdir(home)))

        rc, out = run("--stop")
        check("stop with nothing running is a no-op, not an error", rc == 0, f"rc={rc} {out}")

        daemon = subprocess.Popen(
            [binary, "--headless", "-d", downloads],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        # Give it time to bind and take the lock.
        deadline = time.time() + 30
        while time.time() < deadline:
            rc, out = run("--status")
            if "background session" in out:
                break
            time.sleep(0.5)
        check("headless session starts and is reported", "background session" in out, out)

        rc, out = run("--headless")
        check("a second headless refuses", rc != 0 and "already running" in out, f"rc={rc} {out}")

        # The bug this whole subsystem exists to prevent: two processes sharing
        # one session silently lose torrents.
        rc, out = run("--status")
        first_pid = daemon.pid
        check("status names the owning pid", str(first_pid) in out, out)

        rc, out = run(MAGNET)
        check("a magnet is handed to the running session", rc == 0 and "Added" in out, f"rc={rc} {out}")

        rc, out = run("does-not-exist.torrent")
        check(
            "a .torrent path is refused rather than resolved in the daemon's cwd",
            rc != 0 and "magnet" in out.lower(),
            f"rc={rc} {out}",
        )

        # Must terminate even though the engine is busy resolving a magnet that
        # will never resolve.
        start = time.time()
        rc, out = run("--stop", timeout=60)
        elapsed = time.time() - start
        check("stop works while an unresolvable magnet is being added", rc == 0, f"rc={rc} {out}")
        check("stop is prompt, not a timeout", elapsed < 15, f"{elapsed:.1f}s")

        daemon.wait(timeout=30)
        rc, out = run("--status")
        check("nothing is running afterwards", "No TorrentTUI" in out, out)

        # A crash must not leave a lock that needs manual clearing: the kernel
        # releases it, so the next launch just works.
        daemon = subprocess.Popen(
            [binary, "--headless", "-d", downloads],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 30
        while time.time() < deadline:
            if "background session" in run("--status")[1]:
                break
            time.sleep(0.5)
        daemon.kill()
        daemon.wait(timeout=30)
        rc, out = run("--status")
        check("a killed session leaves no stale lock", "No TorrentTUI" in out, out)
        daemon = None

        if os.name == "posix":
            check_mcp(binary, env, home, lambda: run("--status")[1])
    finally:
        if daemon is not None and daemon.poll() is None:
            daemon.kill()
        shutil.rmtree(home, ignore_errors=True)

    print()
    if failures:
        print(f"{len(failures)} check(s) failed: {', '.join(failures)}")
        sys.exit(1)
    print("all session checks passed")


if __name__ == "__main__":
    main()
