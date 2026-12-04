#!/usr/bin/env python3
"""Verify the shipped Ctrl+V and Ctrl+C bindings (Linux, tmux 3.4+)."""
import base64
import fcntl
import os
from pathlib import Path
import pty
import shlex
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import time

root = Path(__file__).resolve().parents[1]
samples = int(sys.argv[1]) if len(sys.argv) > 1 else 0
text = "Facebook próba — árvíztűrő\n".encode()
png = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGO4a/wfAAQAAhAO"
    "pxbfAAAAAElFTkSuQmCC"
)


def wait_for(predicate):
    for _ in range(120):
        if result := predicate():
            return result
        time.sleep(0.025)
    raise AssertionError("timed out waiting for tmux")


with tempfile.TemporaryDirectory() as directory:
    tmp = Path(directory)
    (tmp / "clipboard.txt").write_bytes(text)
    (tmp / "clipboard.png").write_bytes(png)
    bridge = tmp / "flashpaste-gnome-clipboard"
    bridge.write_text("""#!/bin/sh
case "$FP_KIND" in
    text) cat "$FP_TMP/clipboard.txt" >&3; echo text ;;
    png) cat "$FP_TMP/clipboard.png" >&3; echo png ;;
    *) echo read >>"$FP_TMP/failed-reads"; exit 1 ;;
esac
""")
    trigger = tmp / "flashpaste-trigger"
    trigger.write_text('#!/bin/sh\nprintf "%s\\n" "$1" >>"$FP_TMP/fallback"\n')
    for stub in (bridge, trigger):
        stub.chmod(0o700)

    reader = tmp / "reader.py"
    reader.write_text("""import ctypes, os, sys, time, tty
ctypes.CDLL(None).prctl(15, sys.argv[2].encode(), 0, 0, 0)
tty.setraw(0)
os.write(1, b"\\x1b[?2004h")
if sys.argv[2] == "codex":
    os.write(1, b"\\x1b[?1002h\\x1b[?1006h")
os.write(1, b"flashpaste copy test")
with open(sys.argv[1], "ab", buffering=0) as out, open(sys.argv[1] + ".arrivals", "a", buffering=1) as arrivals:
    tail = b""
    while True:
        data = os.read(0, 65536)
        received = time.monotonic_ns()
        out.write(data)
        combined = tail + data
        marker = b"\\x1b[201~"
        for _ in range(combined.count(marker)):
            print(received, file=arrivals)
        tail = combined[-(len(marker) - 1):]
""")
    env = dict(os.environ, PATH=f"{tmp}:{root / 'bin'}:{os.environ['PATH']}",
               TERM="xterm-256color", FP_TMP=str(tmp), XDG_CACHE_HOME=str(tmp / "cache"),
               XDG_RUNTIME_DIR=str(tmp),
               WAYLAND_DISPLAY="fixture", FLASHPASTE_REAL_WL_PASTE="/bin/false",
               DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
    for key in ("TMUX", "TMUX_PANE", "DISPLAY"):
        env.pop(key, None)
    base = ["tmux", "-S", str(tmp / "tmux.sock"), "-f", "/dev/null"]

    def tmux(*args):
        return subprocess.check_output(base + list(args), env=env, text=True).strip()

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    attached = refs = None
    try:
        for pane, name in (("target", "codex"), ("claude", "claude"), ("other", "plain-shell")):
            out = tmp / pane
            tmux("new-session", "-ds", pane, "python3", str(reader), str(out), name)
            wait_for(out.exists)
        tmux("source-file", str(root / "examples/tmux.conf.snippet"))
        tmux("set", "-g", "@flashpaste-native-codex-image", "on")
        attached = subprocess.Popen(base + ["-T", "clipboard", "attach", "-t", "target"], env=env,
                                    stdin=slave, stdout=slave, stderr=slave)
        client = wait_for(lambda: tmux("list-clients", "-F", "#{client_name}"))
        pane_id = tmux("display-message", "-p", "-t", "target", "#{pane_id}")
        refs = Path("/tmp/flashpaste-codex-" + tmux("display-message", "-p", "#{pid}"))
        binding = tmux("list-keys", "-T", "root", "C-v", ";", "unbind", "-n", "C-v")
        subprocess.run(base + ["source-file", "-"], env=env, check=True,
                       input=binding + "\n", text=True)
        assert tmux("list-keys", "-T", "root", "C-v") == binding

        def paste(kind):
            tmux("set-environment", "-g", "FP_KIND", kind)
            tmux("send-keys", "-K", "-c", client, "C-v")

        out = tmp / "target"
        start, end = b"\x1b[200~", b"\x1b[201~"
        # Drive the actual client input parser: send-keys -K would skip the
        # Kitty repeat/release encodings that used to leak through to the app.
        tmux("set", "-s", "extended-keys", "always")
        tmux("set-environment", "-g", "FP_KIND", "text")
        os.write(master, b"\x03\x16\x1b[118;5:2u\x1b[118;5:3u"
                         b"\x1b[118:86;5:2u\x1b[118:86;5:3u\x07")
        wait_for(lambda: out.read_bytes().endswith(b"\x07"))
        received = out.read_bytes()
        assert received == b"\x03" + start + text + end + b"\x07", received
        wait_for(lambda: not list(refs.glob("ref-*")))
        out.write_bytes(b"")

        paste("text")
        received = wait_for(lambda: out.read_bytes() if end in out.read_bytes() else None)
        assert received == start + text + end, received
        wait_for(lambda: not list(refs.glob("ref-*")))

        out.write_bytes(b"")
        paste("png")
        received = wait_for(lambda: out.read_bytes() if end in out.read_bytes() else None)
        assert received.startswith(start) and received.endswith(end), received
        path, = shlex.split(received[len(start):-len(end)].decode())
        assert Path(path).read_bytes() == png
        wait_for(lambda: not list(refs.glob("ref-*")))
        out.write_bytes(b"")

        # Alternate destinations and replace the clipboard immediately before
        # the physical key. Compare the full pane stream, not just its prefix.
        repetitions = samples or 1
        durations = {}
        for agent, pane in (("codex", "target"), ("claude", "claude")):
            tmux("switch-client", "-c", client, "-t", pane)
            dest = tmp / pane
            arrivals = tmp / (pane + ".arrivals")
            for kind in ("text", "png"):
                tmux("set-environment", "-g", "FP_KIND", kind)
                for i in range(repetitions):
                    dest.write_bytes(b"")
                    arrivals.write_bytes(b"")
                    if kind == "text":
                        fresh = f"{agent}: current clipboard {i}\n".encode()
                        (tmp / "copy-next.txt").write_bytes(fresh)
                        (tmp / "copy-next.txt").replace(tmp / "clipboard.txt")
                    began = time.monotonic_ns()
                    os.write(master, b"\x16\x1b[118;5:2u\x1b[118;5:3u\x07")
                    wait_for(lambda: dest.read_bytes().endswith(b"\x07"))
                    result = dest.read_bytes()
                    assert result.count(start) == result.count(end) == 1, result
                    body = result[len(start):-len(end + b"\x07")]
                    if kind == "png":
                        image_path, = shlex.split(body.decode())
                        assert Path(image_path).read_bytes() == png
                    else:
                        assert result == start + fresh + end + b"\x07", result
                    timing = arrivals.read_text().splitlines()
                    assert len(timing) == 1, timing
                    durations.setdefault((agent, kind), []).append((int(timing[0]) - began) / 1e6)
                    wait_for(lambda: not list(refs.glob("ref-*")))
            sibling = tmp / ("claude" if pane == "target" else "target")
            assert sibling.read_bytes() == b""
            dest.write_bytes(b"")
        (tmp / "clipboard.txt").write_bytes(text)
        if samples:
            for (agent, kind), values in durations.items():
                ranked = sorted(values)
                p95 = ranked[(len(ranked) * 95 + 99) // 100 - 1]
                print(f"{agent:6} {kind:4} key→pane n={len(values)} p50={statistics.median(values):.1f} ms p95={p95:.1f} ms")
        tmux("switch-client", "-c", client, "-t", "target")

        def clipboard_errors():
            return sum(line.endswith(" message: Clipboard is empty or unavailable")
                       for line in tmux("show-messages").splitlines())

        messages_before = clipboard_errors()
        tmux("set-environment", "-g", "FP_KIND", "unsupported")
        os.write(master, b"\x16\x1b[118;5:2u\x1b[118;5:3u\x07")
        fallback = tmp / "fallback"
        wait_for(lambda: out.read_bytes().endswith(b"\x07"))
        assert not fallback.exists(), "an unavailable live selection must not enter the stale fallback"
        assert out.read_bytes() == b"\x07"
        assert clipboard_errors() == messages_before + 1
        assert (tmp / "failed-reads").read_text().splitlines() == ["read"]
        tmux("set", "-g", "@flashpaste-native-codex-image", "off")
        paste("unsupported")
        wait_for(fallback.exists)
        assert fallback.read_text().splitlines() == [pane_id]
        tmux("set", "-g", "@flashpaste-native-codex-image", "on")

        # A custom menu on release must explicitly consume the press. The
        # shipped multi-click guards must also keep subsequent presses out.
        subprocess.run(base + ["source-file", "-"], env=env, text=True, check=True,
                       input="bind -n MouseDown3Pane { }\nbind -n MouseUp3Pane { }\n")
        wait_for(lambda: tmux("display", "-pt", pane_id, "#{mouse_any_flag}") == "1")
        out.write_bytes(b"")
        os.write(master, b"\x1b[<2;5;4M\x1b[<2;5;4m" * 3 + b"\x07")
        wait_for(lambda: out.read_bytes().endswith(b"\x07"))
        assert out.read_bytes() == b"\x07", out.read_bytes()

        out = tmp / "other"
        assert not out.read_bytes()
        tmux("switch-client", "-c", client, "-t", "other")
        paste("text")
        received = wait_for(lambda: out.read_bytes() if end in out.read_bytes() else None)
        assert received == start + text + end, received
        out.write_bytes(b"")
        tmux("set", "-g", "@flashpaste-native-codex-image", "off")
        paste("png")
        wait_for(lambda: len(fallback.read_text().splitlines()) == 2)
        assert not out.read_bytes()

        copy = tmp / "copied"
        copier = tmp / "copy"
        copier.write_text('#!/bin/sh\ncat >"$FP_TMP/copied"\n')
        copier.chmod(0o700)
        tmux("set", "-g", "@clip", str(copier))
        os.set_blocking(master, False)
        screen = bytearray()
        selection = b"flashpaste copy test\n"

        def clipboard_osc():
            try:
                screen.extend(os.read(master, 65536))
            except BlockingIOError:
                pass
            return b"\x1b]52;;" + base64.b64encode(selection) + b"\x07" in screen

        for mode, setting in (("vi", "on"), ("emacs", "off")):
            tmux("set", "-w", "-t", "other", "mode-keys", mode)
            tmux("set", "-g", "set-clipboard", setting)
            tmux("copy-mode", "-t", "other")
            tmux("send-keys", "-t", "other", "-X", "select-line")
            tmux("send-keys", "-K", "-c", client, "C-c")
            wait_for(lambda: tmux("display-message", "-p", "-t", "other", "#{pane_in_mode}") == "0")
            if setting == "on":
                wait_for(clipboard_osc)
                assert not copy.exists()
            else:
                wait_for(lambda: copy.exists() and copy.read_bytes() == selection.removesuffix(b"\n"))
        os.write(master, b"\x03")
        wait_for(lambda: out.read_bytes() == b"\x03")
        print("tmux clipboard routing, keyboard and mouse guards, copy and legacy fallback")
    finally:
        subprocess.run(base + ["kill-server"], env=env, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL)
        if attached:
            attached.wait(timeout=2)
        os.close(slave)
        os.close(master)
        if refs and refs.is_dir():
            for ref in refs.glob("ref-*"):
                ref.unlink()
            refs.rmdir()
