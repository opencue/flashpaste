#!/usr/bin/python3
"""Use a private session bus and synthetic payloads; never touch the desktop.

Run: python3 tests/gnome-clipboard-daemon.test.py DAEMON TRIGGER [samples]
"""
import contextlib
import json
import os
from pathlib import Path
import random
import select
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import zlib

NAME = "org.flashpaste.Clipboard"
OBJ = "/org/flashpaste/Clipboard"
ROOT = Path(__file__).resolve().parents[1]


def mock(runtime):
    from gi.repository import Gio, GLib

    conn = Gio.bus_get_sync(Gio.BusType.SESSION)
    iface, = Gio.DBusNodeInfo.new_for_xml(f"""<node><interface name="{NAME}">
      <method name="ReadPaste"><arg type="s" direction="in"/>
      <arg type="h" direction="in"/><arg type="s" direction="out"/></method>
    </interface></node>""").interfaces

    def read(_conn, _sender, _path, _iface, _method, parameters, invocation):
        token, handle = parameters.unpack()
        with (runtime / "reads").open("a") as log:
            log.write("1")
        kind = ""
        if token == (runtime / "flashpaste-clipboard.token").read_text():
            fd, kind = (invocation.get_message().get_unix_fd_list().get(handle),
                        (runtime / "kind").read_text())
            with os.fdopen(fd, "wb") as stream:
                stream.write((runtime / "payload").read_bytes())
            if kind == "delayed-text":
                time.sleep(.78)
                kind = "text"
            elif kind == "slow":
                time.sleep(1.05)
                kind = ""
        invocation.return_value(GLib.Variant("(s)", (kind,)))

    conn.register_object(OBJ, iface, read, None, None)
    reply = conn.call_sync(
        "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "RequestName", GLib.Variant("(su)", (NAME, 4)), GLib.VariantType.new("(u)"),
        Gio.DBusCallFlags.NONE, 1000, None,
    )
    assert reply.unpack() == (1,)
    print("ready", flush=True)
    GLib.MainLoop().run()


@contextlib.contextmanager
def worker(*cmd, **options):
    with subprocess.Popen(cmd, **options) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()


def png_fixture():
    def chunk(tag, data):
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data)))

    rng = random.Random(42)
    rows = b"".join(b"\0" + rng.randbytes(128 * 3) for _ in range(128))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 128, 128, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def run(daemon, trigger, samples):
    with tempfile.TemporaryDirectory(prefix="flashpaste-test-") as directory:
        runtime = Path(directory)
        clipboard_token = runtime / "flashpaste-clipboard.token"
        clipboard_token.write_text("test-only-token")
        env = dict(os.environ, XDG_RUNTIME_DIR=directory, XDG_CACHE_HOME=directory,
                   HOME=directory, FLASHPASTE_CLIPBOARD_WATCH="0")
        log = runtime / "reads"
        log.touch()
        target = runtime / "result"
        socket_path = runtime / "flashpaste.sock"
        image = png_fixture()
        native = [trigger, "--read-clipboard"]
        legacy = [ROOT / "bin/flashpaste-gnome-clipboard"]

        def clipboard(kind, content):
            (runtime / "kind").write_text(kind)
            (runtime / "payload").write_bytes(content)

        def check(cmd, expected, code=0, reads=1, **overrides):
            before = log.stat().st_size
            target.write_bytes(b"")
            start = time.perf_counter_ns()
            result = subprocess.run(
                ["bash", "-c", 'out=$1; shift; exec "$@" 3<>"$out"', "test", target, *cmd],
                env=env | overrides, capture_output=True, timeout=3,
            )
            ms = (time.perf_counter_ns() - start) / 1e6
            assert result.returncode == code, (cmd, result.returncode, result.stderr)
            if expected is not None:
                kind, content = expected
                assert result.stdout == kind.encode() + b"\n" and target.read_bytes() == content
            else:
                assert result.stdout == b"" and target.stat().st_size == 0
            assert log.stat().st_size - before == reads
            return ms

        with worker("/usr/bin/python3", __file__, "--mock", directory,
                    env=env, stdout=subprocess.PIPE) as service:
            assert select.select([service.stdout], [], [], 5)[0], "mock service failed to start"
            assert service.stdout.readline() == b"ready\n"
            check(native, None, code=2, reads=0)
            with worker(daemon, "--no-x11", "--no-wayland", "--no-inotify", "--socket",
                        socket_path, env=env, stdout=subprocess.DEVNULL):
                for _ in range(200):
                    if socket_path.is_socket():
                        break
                    time.sleep(.01)
                assert socket_path.is_socket(), "daemon failed to start"
                text = "Első sor\tforint\r\nMásodik sor".encode()
                clipboard("text", text)
                cold = check(native, ("text", text))
                check(native, None, code=2, reads=0,
                      DBUS_SESSION_BUS_ADDRESS="unix:path=/wrong-session")
                clipboard_token.write_text("rotated-token")
                clipboard("text", b"new selection")
                check(native, ("text", b"new selection"))
                for kind, content in [("", b""), ("text", b"\xff"), ("text", b"\x1b[A"),
                                      ("text", b"x" * (1024 * 1024 + 1)),
                                      ("png", b"x" * (16 * 1024 * 1024 + 1))]:
                    clipboard(kind, content)
                    check(native, None, code=1)
                clipboard("png", image)
                check(native, ("png", image))
                # Exercise the actual tmux helper's new selection and verify
                # an empty native result never starts the Python bridge.
                bindir = runtime / "bin"
                bindir.mkdir()
                (bindir / "flashpaste-trigger").symlink_to(trigger)
                (bindir / "flashpaste-gnome-clipboard").symlink_to(legacy[0])
                refs = Path(f"/tmp/flashpaste-codex-{os.getpid()}")
                refs.mkdir(mode=0o700)
                ref = refs / f"ref-{os.getpid()}-1"
                try:
                    shell = ["bash", ROOT / "bin/flashpaste-paste-codex-image.sh",
                             "on", "0", "99999999", f"{os.getpid()}-1", "clipboard"]
                    shell_env = env | {
                        "PATH": f"{bindir}:{env['PATH']}", "WAYLAND_DISPLAY": "test-not-a-display",
                        "FLASHPASTE_PROC_ROOT": str(runtime), "FLASHPASTE_REAL_WL_PASTE": "/bin/false",
                    }
                    for kind, content, status in [
                        ("text", text, 0), ("delayed-text", text, 0), ("", b"", 1), ("slow", b"", 1),
                    ]:
                        clipboard(kind, content)
                        before = log.stat().st_size
                        assert subprocess.run(shell, env=shell_env, timeout=3).returncode == status
                        assert log.stat().st_size - before == 1
                        if status == 0:
                            assert ref.read_bytes() == text
                            ref.unlink()
                finally:
                    ref.unlink(missing_ok=True)
                    refs.rmdir()
                # The mock processes requests serially. Let its late reply
                # finish before trying an unrelated clipboard request.
                time.sleep(.35)
                clipboard("png", b"x" * (16 * 1024 * 1024))
                request = json.dumps({
                    "op": "read_clipboard", "session_bus": env["DBUS_SESSION_BUS_ADDRESS"],
                }).encode()
                with socket.socket(socket.AF_UNIX) as stalled:
                    stalled.settimeout(3)
                    stalled.connect(str(socket_path))
                    stalled.sendall(struct.pack("<I", len(request)) + request)
                    with stalled.makefile("rb") as reader:
                        size, = struct.unpack("<I", reader.read(4))
                        assert json.loads(reader.read(size))["bytes"] == 16 * 1024 * 1024
                        time.sleep(1.25)
                        assert len(reader.read()) < 16 * 1024 * 1024, "write outlived its deadline"
                print("PASS: text, PNG, delayed single read, write deadline, invalid payloads, private session")
                if samples:
                    print(f"Native first call: {cold:.1f} ms")
                    for kind, content in [("text", text), ("png", image)]:
                        clipboard(kind, content)
                        times = {key: [] for key in ("legacy", "native")}
                        pair = [("legacy", legacy), ("native", native)]
                        for i in range(samples):
                            for key, command in pair[::(-1 if i % 2 else 1)]:
                                times[key].append(check(command, (kind, content)))
                        for key, values in times.items():
                            ordered = sorted(values)
                            p95 = ordered[(len(ordered) * 95 + 99) // 100 - 1]
                            print(f"{kind:4} {key:6} n={samples} p50={statistics.median(values):.1f} ms"
                                  f" p95={p95:.1f} ms")


if __name__ == "__main__":
    if sys.argv[1] == "--mock":
        mock(Path(sys.argv[2]))
    elif sys.argv[1] == "--private":
        run(*(Path(arg).resolve() for arg in sys.argv[2:4]),
            int(sys.argv[4]) if len(sys.argv) > 4 else 0)
    else:
        sys.exit(subprocess.call([
            "dbus-run-session", "--", "/usr/bin/python3", __file__, "--private", *sys.argv[1:],
        ]))
