#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
probe="$repo/bin/flashpaste-paste-codex-image.sh"
tmp=$(mktemp -d)
ref_dir="/tmp/flashpaste-codex-$$"
mkdir -m 700 "$ref_dir"
trap 'rm -rf "$tmp" "$ref_dir"' EXIT
token="$$-42"
ref="$ref_dir/ref-$token"

cat >"$tmp/wl-paste" <<'END'
#!/bin/sh
case "$*" in
  "--list-types")
    [ "${WL_SLOW:-0}" = 0 ] || sleep 4
    printf '%s\n' "${WL_TYPES:-}"
    ;;
  "-t image/png")
    [ "${WL_READ_DELAY:-0}" = 0 ] || sleep "$WL_READ_DELAY"
    write_png "${WL_BYTES:-32}"
    if [ "${BRIDGE_KIND:-}" = late ]; then
        : >"$TEST_TMP/fallback-wrote"
        until [ -e "$TEST_TMP/bridge-wrote" ]; do sleep .01; done
    fi
    ;;
  *) exit 2 ;;
esac
END
cat >"$tmp/xclip" <<'END'
#!/bin/sh
case "$*" in
  "-selection clipboard -t TARGETS -o") printf '%s\n' "${X_TYPES:-}" ;;
  "-selection clipboard -t image/png -o")
    write_png "${X_BYTES:-32}"
    if [ -n "${EXPOSE_REFS_DIR:-}" ]; then chmod 755 -- "$EXPOSE_REFS_DIR"; fi
    ;;
  *) exit 2 ;;
esac
END
for clipboard in "$tmp/wl-paste" "$tmp/xclip"; do
    sed -i '2i . "$TEST_TMP/png-fixture"' "$clipboard"
done
cat >"$tmp/timeout" <<'END'
#!/bin/sh
# Keep the real short deadline for the timeout case, not for fake clipboard
# providers that may wait for CPU on a busy runner.
kill_after=
if [ "$1" = -k ]; then
    kill_after=$2
    shift 2
fi
if [ "${WL_SLOW:-0}" = 0 ] &&
    { [ "${WL_READ_DELAY:-0}" = 0 ] || [ "$3" != -t ]; }; then
    shift
    set -- 3s "$@"
fi
if [ -n "$kill_after" ]; then set -- -k "$kill_after" "$@"; fi
exec /usr/bin/timeout "$@"
END
cat >"$tmp/logger" <<'END'
#!/bin/sh
printf '%s\n' "$*" >>"$TEST_TMP/fallback.log"
END
cat >"$tmp/png-fixture" <<'END'
write_png() {
    if [ "$1" -ge 32 ]; then
        printf '\211PNG\015\012\032\012\000\000\000\015IHDR'
        head -c "$(($1 - 28))" /dev/zero
        printf '\000\000\000\000IEND\256\102\140\202'
    elif [ "$1" -gt 0 ]; then
        printf 'not a PNG'
    fi
}
END
chmod +x "$tmp/"*
export PATH="$tmp:$PATH" FLASHPASTE_REAL_WL_PASTE="$tmp/wl-paste"
export FLASHPASTE_PROC_ROOT="$tmp/proc" TEST_TMP="$tmp" XDG_CACHE_HOME="$tmp/cache"
cat >"$tmp/find" <<'END'
#!/bin/sh
case "$1" in /tmp/flashpaste-codex-*) : >>"$TEST_TMP/ref-sweep" ;; esac
exec /usr/bin/find "$@"
END
chmod +x "$tmp/find"
mkdir -p "$FLASHPASTE_PROC_ROOT"/{100,789/task/789,790}
printf '100 (shell) S 1 100 100 42 789 0\n' >"$FLASHPASTE_PROC_ROOT/100/stat"
printf '789 (node) S 100 789 100 42 789 0\n' >"$FLASHPASTE_PROC_ROOT/789/stat"
# Linux emits a trailing space, not a newline, for /proc/PID/.../children.
printf '790 ' >"$FLASHPASTE_PROC_ROOT/789/task/789/children"
printf '790 (codex) S 789 789 100 42 789 0\n' >"$FLASHPASTE_PROC_ROOT/790/stat"
unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY

assert_probe() {
    local want=$1 got=0
    shift
    rm -f "$ref"
    env "$@" "$probe" on 0 100 "$token" "${paste_mode:-}" || got=$?
    [[ $got = "$want" ]] || { echo "expected $want, got $got: $*" >&2; exit 1; }
    if [[ $want = 0 ]]; then
        [[ -f $(staged_path) ]] || exit 1
    else
        [[ ! -e $ref ]] || exit 1
    fi
}

staged_path() {
    local value
    value=$(cat "$ref")
    printf '%s' "${value:1:-1}"
}

export WL_BYTES=48 X_BYTES=48
assert_probe 0 DISPLAY=:1 X_TYPES=image/png
[[ ! -e $tmp/ref-sweep ]] || { echo 'swept an empty reference directory' >&2; exit 1; }
assert_probe 0 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png
assert_probe 0 DISPLAY=:1 WAYLAND_DISPLAY=wayland-0 X_TYPES=image/png WL_TYPES=image/png
assert_probe 0 DISPLAY=:1 X_TYPES=$'TARGETS\nimage/png\ntext/html'
assert_probe 0 WAYLAND_DISPLAY=wayland-0 WL_TYPES=$'image/png\ntext/html;charset=utf-8'
# Chrome's native "Copy image" includes Mozilla's URL metadata as well as HTML.
chrome_image=$'text/x-moz-url\nchromium/x-source-url\nimage/png\ntext/html'
assert_probe 0 DISPLAY=:1 X_TYPES="$chrome_image"
assert_probe 0 WAYLAND_DISPLAY=wayland-0 WL_TYPES="$chrome_image"
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=$'text/x-moz-url\ntext/html'
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES="$chrome_image"$'\ntext/plain'
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=$'image/png\ntext/html\ntext/plain;charset=utf-8'
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=$'image/png\ntext/html\ntext/uri-list'
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=text/html
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=$'image/png\ntext/html-other'
# A stale XWayland image must never override authoritative Wayland text,
# a silent clipboard, or a timed-out clipboard owner.
assert_probe 1 DISPLAY=:1 WAYLAND_DISPLAY=wayland-0 X_TYPES=image/png WL_TYPES=text/plain
assert_probe 1 DISPLAY=:1 WAYLAND_DISPLAY=wayland-0 X_TYPES=image/png
assert_probe 1 DISPLAY=:1 WAYLAND_DISPLAY=wayland-0 X_TYPES=image/png WL_TYPES=image/png WL_SLOW=1
grep -q 'backend=wayland phase=probe-types status=124' "$tmp/fallback.log"
assert_probe 0 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_READ_DELAY=2
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_READ_DELAY=6
grep -q 'backend=wayland phase=read-png status=124' "$tmp/fallback.log"
assert_probe 0 DISPLAY=:1 WAYLAND_DISPLAY=wayland-0 X_TYPES=UTF8_STRING WL_TYPES=image/png
assert_probe 1 DISPLAY=:1 X_TYPES=$'image/png\nUTF8_STRING'
assert_probe 1 DISPLAY=:1 X_TYPES=image/png-not-a-real-type
assert_probe 0 DISPLAY=:1 X_TYPES=image/png X_BYTES=3147775
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_BYTES=0
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_BYTES=15
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_BYTES=16777217
assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_BYTES=17825792
assert_probe 0 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png WL_BYTES=16777216
rm -- "$(staged_path)"
! env DISPLAY=:1 X_TYPES=image/png "$probe" off 0 100 "$token" || exit 1
! env DISPLAY=:1 X_TYPES=image/png "$probe" on 1 100 "$token" || exit 1

cache="$XDG_CACHE_HOME/flashpaste/codex-attachments"
before=$(find "$cache" -maxdepth 1 -name '*.png' -printf '.' | wc -c)
# A late permission change during the read must not leave a paste reference.
paste_mode=clipboard assert_probe 1 DISPLAY=:1 X_TYPES=image/png X_BYTES=3147775 EXPOSE_REFS_DIR="$ref_dir"
grep -q 'backend=x11 phase=reference-owner status=1' "$tmp/fallback.log"
[[ $(find "$cache" -maxdepth 1 -name '*.png' -printf '.' | wc -c) == "$before" ]]
chmod 700 "$ref_dir"
paste_mode=clipboard assert_probe 0 DISPLAY=:1 X_TYPES=image/png X_BYTES=3147775

assert_probe 0 DISPLAY=:1 X_TYPES=image/png
first=$(staged_path)
assert_probe 0 DISPLAY=:1 X_TYPES=image/png
second=$(staged_path)
[[ $first != "$second" && -f $first && -f $second ]]
touch -d '2 days ago' "$first"
truncate -s 125829120 "$cache/image.AAAAAAAA.png"
assert_probe 0 DISPLAY=:1 X_TYPES=image/png
[[ -f $first && -f $second ]]
truncate -s 134217728 "$cache/image.AAAAAAAA.png"
touch -d '2 days ago' "$cache/image.AAAAAAAA.png"
assert_probe 0 DISPLAY=:1 X_TYPES=image/png
[[ ! -f $first && -f $second ]]
truncate -s 134217728 "$cache/image.AAAAAAAA.png"
assert_probe 1 DISPLAY=:1 X_TYPES=image/png
[[ -f $second ]]
rm "$cache/image.AAAAAAAA.png"

# A dedicated screenshot action never touches the clipboard (even if it now
# contains text), never chooses an expired file, and copies immutable bytes.
shots="$tmp/Screen shots"
mkdir -- "$shots"
bash -c '. "$TEST_TMP/png-fixture"; write_png 70' >"$shots/Screenshot from older.png"
bash -c '. "$TEST_TMP/png-fixture"; write_png 100' >"$shots/Screenshot from newest.png"
bash -c '. "$TEST_TMP/png-fixture"; write_png 150' >"$shots/flashpaste-clip-latest.png"
touch -d '25 seconds ago' "$shots/Screenshot from older.png"
touch -d '5 seconds ago' "$shots/Screenshot from newest.png"
run_screenshot() {
    rm -f -- "$ref"
    env WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false DISPLAY=:1 X_TYPES=image/png \
        FLASHPASTE_SCREENSHOTS_DIR="$shots" "$probe" on 0 100 "$token" screenshot
}
run_screenshot
cmp -- "$shots/Screenshot from newest.png" "$(staged_path)"
touch -d '2 minutes ago' "$shots/"Screenshot*.png
! run_screenshot || exit 1
[[ ! -e $ref ]]

# The same Paste action can consume the real compositor's current offer
# without launching wl-paste or preferring a stale X11 image.
cat >"$tmp/flashpaste-gnome-clipboard" <<'END'
#!/bin/sh
case "${BRIDGE_KIND:-}" in
    png) . "$TEST_TMP/png-fixture"; write_png 80 >&3; printf 'png\n' ;;
    text) cat "$TEST_TMP/live-text" >&3; printf 'text\n' ;;
    retry-text)
        if [ ! -e "$TEST_TMP/bridge-retried" ]; then
            : >"$TEST_TMP/bridge-retried"
            printf 'This rejected transfer must not appear in the paste.' >&3
            exit 1
        fi
        cat "$TEST_TMP/live-text" >&3
        printf 'text\n'
        ;;
    late)
        [ ! -e "$TEST_TMP/bridge-pending" ] || exit 1
        : >"$TEST_TMP/bridge-pending"
        (
            while [ ! -e "$TEST_TMP/fallback-wrote" ]; do sleep .01; done
            printf 'late write' >&3
            : >"$TEST_TMP/bridge-wrote"
        ) </dev/null >/dev/null 2>&1 &
        exit 1
        ;;
    *) exit 1 ;;
esac
END
chmod +x "$tmp/flashpaste-gnome-clipboard"
printf '790 (node) S 789 789 100 42 789 0\n' >"$FLASHPASTE_PROC_ROOT/790/stat"
# A shell without an agent gets the path of the image, never another backend.
paste_mode=clipboard assert_probe 0 WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false BRIDGE_KIND=png
[[ $(wc -c <"$(staged_path)") = 80 ]]
paste_mode=clipboard assert_probe 1 WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png BRIDGE_KIND=none
for agent in claude codex; do
    printf '790 (%s) S 789 790 100 42 789 0\n' "$agent" >"$FLASHPASTE_PROC_ROOT/790/stat"
    assert_probe 1 DISPLAY=:1 X_TYPES=image/png
    # An agent in the background does not count: the shell gets the path.
    paste_mode=clipboard assert_probe 0 FLASHPASTE_CODEX_CTRL_V=1 WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false BRIDGE_KIND=png
    printf '790 (%s) S 789 789 100 42 789 0\n' "$agent" >"$FLASHPASTE_PROC_ROOT/790/stat"
    paste_mode=clipboard assert_probe 0 WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false BRIDGE_KIND=png
    [[ $(wc -c <"$(staged_path)") = 80 ]]
done
# Only Codex in the foreground, and only when the caller asks, gets its own key.
paste_mode=clipboard assert_probe 4 FLASHPASTE_CODEX_CTRL_V=1 WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false BRIDGE_KIND=png
printf 'Új szöveg\nmásodik sor\n\n' >"$tmp/live-text"
env WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false DISPLAY=:1 \
    X_TYPES=image/png BRIDGE_KIND=text "$probe" on 0 100 "$token" clipboard
cmp "$tmp/live-text" "$ref"
[[ $(stat -c '%a' "$ref") = 600 ]]
rm -- "$ref"
env WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false DISPLAY=:1 \
    X_TYPES=image/png BRIDGE_KIND=retry-text "$probe" on 0 100 "$token" clipboard
cmp "$tmp/live-text" "$ref"
! env WAYLAND_DISPLAY=wayland-0 FLASHPASTE_REAL_WL_PASTE=/bin/false BRIDGE_KIND=text \
    "$probe" on 0 100 "$token" || exit 1 # old menu must never leave a text reference
env WAYLAND_DISPLAY=wayland-0 WL_TYPES=image/png BRIDGE_KIND=late "$probe" on 0 100 "$token" clipboard
[[ -f $(staged_path) ]]
rm -- "$tmp/flashpaste-gnome-clipboard"

# Validate real client-side size and terminal-safe text checks, without GNOME.
if [[ -x /usr/bin/python3 ]]; then
    /usr/bin/python3 - "$repo/bin/flashpaste-gnome-clipboard" <<'PY'
import os
import runpy
import sys
import tempfile

valid = runpy.run_path(sys.argv[1])["valid_payload"]
with tempfile.TemporaryFile() as data:
    for kind, value, expected in (
        ("text", "árvíz\t\r\n".encode(), True),
        ("text", b"", False),
        ("text", b"\x1b[201~", False),
        ("text", "\u009b201~".encode(), False),
        ("text", b"\xff", False),
        ("unknown", b"contents", False),
        ("png", b"\x89PNG", True),  # the attachment writer checks PNG framing
    ):
        data.seek(0)
        data.truncate()
        data.write(value)
        data.flush()
        assert valid(kind, data.fileno()) == expected
    for kind, max_size in [("text", 1024 * 1024), ("png", 16 * 1024 * 1024)]:
        os.ftruncate(data.fileno(), max_size + 1)
        assert not valid(kind, data.fileno())
PY
fi

# Clean stale client slots only when room is actually needed.
for ((i=100; i<356; i++)); do
    : >"$ref_dir/ref-$$-$i"
done
touch -d '2 days ago' "$ref_dir/ref-$$-100"
assert_probe 0 DISPLAY=:1 X_TYPES=image/png
[[ -e $tmp/ref-sweep && ! -e $ref_dir/ref-$$-100 ]]
touch "$ref_dir/ref-$$-100"
assert_probe 1 DISPLAY=:1 X_TYPES=image/png

echo 'Native image eligibility: PASS'
