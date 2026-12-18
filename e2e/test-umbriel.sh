#!/usr/bin/env bash
# One isolated headless Umbriel, with its own runtime directory and D-Bus.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(realpath "${NDW_BIN:-target/debug/niri-dynamic-workspaces}")
for tool in umbriel foot jq wtype dbus-run-session dbus-send; do command -v "$tool" >/dev/null; done
[[ -x $app ]]

if [[ ${1:-} != --private-bus ]]; then
    run=$(mktemp -d /tmp/ndwu.XXXXXXXX)
    # No host service directories: don't activate portals or session services.
    cat > "$run/dbus.conf" <<'CONFIG'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONFIG
    exec dbus-run-session --config-file="$run/dbus.conf" -- "$0" --private-bus "$run"
fi

run=$2
export XDG_RUNTIME_DIR="$run" XDG_STATE_HOME="$run/state" XDG_CONFIG_HOME="$run/config"
export WAYLAND_DISPLAY=wayland-0 UMBRIEL_SOCKET="$run/umbriel-wayland-0.sock"
export GSK_RENDERER=cairo
unset WAYLAND_SOCKET NIRI_SOCKET DISPLAY NDW_UMBRIEL_INCLUDE
# The app's default include; it makes the file itself on first use.
include="$run/niri-dynamic-workspaces/umbriel.toml"

cleanup() {
    local status=$?
    for pid in "${overlay:-}" "${daemon:-}" "${keyboard:-}" "${server:-}"; do
        [[ -z $pid ]] || kill "$pid" 2>/dev/null || true
    done
    wait || true
    if ((status == 0)); then
        rm -rf "$run"
    else
        echo "Umbriel test logs: $run" >&2
        tail -30 "$run/compositor.log" >&2 || true
    fi
}
trap cleanup EXIT

cat > "$run/umbriel.toml" <<'CONFIG'
[general]
xwayland = false
show_cheatsheet = false
[animation]
enabled = false
[[scratchpad]]
name = "ndw-pad"
spawn_when_empty = "foot --app-id ndw-pad sleep 120"
[include.optional]
files = ["baseline.toml", "$XDG_RUNTIME_DIR/niri-dynamic-workspaces/umbriel.toml"]
CONFIG
cat > "$run/baseline.toml" <<'CONFIG'
[[workspace]]
name = "BASE"
home_output = "HEADLESS-1"
CONFIG
cat > "$run/ndw.toml" <<CONFIG
[template.demo]
programs = ["foot --title ndw-umbriel-e2e sh -c 'sleep 120'"]
title = "Template title"
cwd = "$run/project dir"

[template.plain]
programs = ["true"]

[template.pair]
programs = [
    "sh -c 'sleep .7; exec foot --app-id ndw-first sleep 120'",
    "foot --app-id ndw-second sleep 120",
]
CONFIG
cat > "$run/pads.toml" <<'CONFIG'
[workspace.t]
scratchpad = "ndw-pad"

[workspace.x]
scratchpad = "missing"
CONFIG
mkdir -p "$run/project dir"

start() {
    env -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$run/no-system-bus" \
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_HEADLESS_OUTPUTS=2 WLR_RENDERER=pixman \
        umbriel -c "$run/umbriel.toml" > "$run/compositor.log" 2>&1 & server=$!
    until_true test -S "$UMBRIEL_SOCKET"
}

until_true() {
    for _ in {1..100}; do
        if "$@"; then return; fi
        sleep .05
    done
    printf 'Timed out: %s\n' "$*" >&2
    return 1
}

process_exited() { ! kill -0 "$1" 2>/dev/null; }
ndw() { "$app" -c "$run/ndw.toml" "$@"; }
workspaces() { umbriel workspaces --json | jq -e "$@"; }
windows() { umbriel windows --json | jq -e "$@"; }
# The app's bus name carries a per-socket Umbriel suffix.
daemon_serving() {
    dbus-send --session --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus.ListNames | grep -q '\.Umbriel'
}
pads() { "$app" -c "$run/pads.toml" "$@"; }
pad_shown() { windows --argjson shown "$1" 'any(.[]; .app_id == "ndw-pad" and .scratchpad == "ndw-pad" and .visible == $shown)'; }
pad_has_keyboard() { umbriel focused-window --json | jq -e '.app_id == "ndw-pad"'; }
layer_focused() {
    umbriel layers --json | jq -e 'any(.[]; .namespace == "niri-dynamic-workspaces" and .focused)' >/dev/null
}

start
baseline=$(workspaces -r '.[] | select(.name == "BASE").id')
[[ ! -e $include ]]
ndw switch a --template demo
[[ -s $include ]]
id=$(workspaces -r '.[] | select(.name == "dyn-a" and .focused).id')
# The directory survives the program and is reported for the focused workspace
# and by key; one created without it reports nothing.
test "$(ndw cwd)" = "$run/project dir"
test "$(ndw cwd a)" = "$run/project dir"
ndw switch e --template plain
if ndw cwd >/dev/null 2>&1; then echo "A workspace without cwd must fail" >&2; exit 1; fi
ndw switch a
until_true windows --arg id "$id" 'any(.[]; .title == "ndw-umbriel-e2e" and .workspace == $id)'
ndw --compositor umbriel rename a 'Renamed project'
workspaces --arg id "$id" 'any(.[]; .id == $id and .name == "dyn-a" and .focused)'
windows --arg id "$id" 'any(.[]; .title == "ndw-umbriel-e2e" and .workspace == $id)'

# Move the original window to a freshly created workspace without following,
# then retire the vacated one.
ndw move-window b --no-follow
workspaces --arg id "$id" 'any(.[]; .id == $id and .focused) and any(.[]; .name == "dyn-b" and .window_count == 1)'
ndw delete a
workspaces --arg baseline "$baseline" 'all(.[]; .name != "dyn-a") and any(.[]; .id == $baseline)'
# A retired workspace leaves no directory behind for the next one on its key.
ndw switch a --template plain
if ndw cwd >/dev/null 2>&1; then echo "A recreated workspace must not inherit a cwd" >&2; exit 1; fi
ndw delete a

# Columns follow the template's program order, although the first one's window
# opens last, and the window that had the focus keeps it.
ndw switch p --template pair
windows '[.[] | select(.app_id | startswith("ndw-"))] | sort_by(.column) | map(.app_id) == ["ndw-first", "ndw-second"]'
umbriel focused-window --json | jq -e '.app_id == "ndw-first"'
ndw delete p

# One key across monitors. The existing workspace stays on its own output.
home_output=$(workspaces -r '.[] | select(.name == "dyn-b").output')
other_output=$(workspaces -r --arg home "$home_output" '[.[] | .output | select(. != $home)] | first')
umbriel msg workspace-switch --index 1 --output "$other_output"
ndw switch b
workspaces --arg home "$home_output" 'any(.[]; .name == "dyn-b" and .focused and .output == $home)'
# --here pulls it over instead, window included, and it stays when the include next changes.
umbriel msg workspace-switch --index 1 --output "$other_output"
ndw switch b --here
workspaces --arg other "$other_output" 'any(.[]; .name == "dyn-b" and .focused and .output == $other and .window_count == 1)'
ndw switch h
ndw delete h
workspaces --arg other "$other_output" 'any(.[]; .name == "dyn-b" and .output == $other and .window_count == 1)'

# Keep keyboard capability advertised while GTK binds the seat.
wtype -k F24 -s 60000 & keyboard=$!
ndw switch > "$run/overlay.log" 2>&1 & overlay=$!
until_true layer_focused
# The only configured template would show the picker for a new key. Select the
# existing workspace instead, then open an overlay without templates to create.
wtype -s 100 b -s 100
until_true process_exited "$overlay"
wait "$overlay"
workspaces 'any(.[]; .name == "dyn-b" and .focused)'
"$app" -c /dev/null switch > "$run/overlay.log" 2>&1 & overlay=$!
until_true layer_focused
wtype -s 100 c -s 100
until_true process_exited "$overlay"
wait "$overlay"
workspaces 'any(.[]; .name == "dyn-c" and .focused)'

# A scratchpad key toggles Umbriel's own scratchpad over the workspace: from the
# overlay, where it ends up with the keyboard, and directly.
pads switch > "$run/overlay.log" 2>&1 & overlay=$!
until_true layer_focused
wtype -s 100 t -s 100
until_true process_exited "$overlay"
wait "$overlay"
until_true pad_shown true
until_true pad_has_keyboard
pads switch t
until_true pad_shown false
pads switch > "$run/overlay.log" 2>&1 & overlay=$!
until_true layer_focused
wtype -s 100 t -s 100
until_true process_exited "$overlay"
wait "$overlay"
until_true pad_shown true
until_true pad_has_keyboard
pads switch t
until_true pad_shown false
workspaces 'any(.[]; .name == "dyn-c" and .focused)'
if pads switch x 2> "$run/pads.err"; then echo "An unknown scratchpad must fail" >&2; exit 1; fi
grep -q 'known: ndw-pad' "$run/pads.err"
if pads delete t 2>/dev/null; then echo "A scratchpad must not be deletable" >&2; exit 1; fi
ndw delete c
ndw delete e

# Disconnect the output holding a populated managed workspace. The surviving
# window and workspace should still be reachable by key on the other output.
umbriel output-create NDW-TEST 1280x720 >/dev/null
umbriel msg workspace-switch --index 1 --output NDW-TEST
ndw switch d
virtual_id=$(workspaces -r '.[] | select(.name == "dyn-d" and .output == "NDW-TEST").id')
ndw switch b
ndw move-window d
windows --arg id "$virtual_id" 'any(.[]; .title == "ndw-umbriel-e2e" and .workspace == $id)'
umbriel output-destroy NDW-TEST
ndw switch d
workspaces 'any(.[]; .name == "dyn-d" and .focused and .output != "NDW-TEST" and .window_count == 1)'

# NDW_UMBRIEL_INCLUDE names another file. Umbriel's config does not include
# this one, so creation fails saying so, rolls the file back and launches nothing.
not_watched="$run/not-watched.toml"
if NDW_UMBRIEL_INCLUDE="$not_watched" ndw switch z --template demo 2> "$run/not-watched.err"; then
    echo "Creation without a registered include must fail" >&2
    exit 1
fi
grep -q 'does not include the file' "$run/not-watched.err"
[[ ! -s $not_watched ]]
workspaces 'all(.[]; .name != "dyn-z")'
windows '[.[] | select(.title == "ndw-umbriel-e2e")] | length == 1'

# Deleting a populated workspace closes its window first.
ndw delete d
workspaces 'all(.[]; .name != "dyn-d")'
windows 'all(.[]; .title != "ndw-umbriel-e2e")'

# A restarted compositor loads the include its last run left. The app's first
# call clears those rules, so the keys create workspaces again, programs included.
kill "$keyboard"; wait "$keyboard" || true; keyboard=
kill "$server"; wait "$server"; server=
start
workspaces 'any(.[]; .name == "dyn-b")'
if ndw cwd b >/dev/null 2>&1; then echo "A leftover workspace must have no cwd" >&2; exit 1; fi
workspaces 'all(.[]; .name != "dyn-b") and any(.[]; .name == "BASE")'
ndw switch b --template demo
until_true windows 'any(.[]; .title == "ndw-umbriel-e2e")'
test "$(ndw cwd b)" = "$run/project dir"

# The daemon retires an empty workspace once focus leaves it (auto_delete_empty)
# and keeps the populated one.
ndw daemon > "$run/daemon.log" 2>&1 & daemon=$!
# A call racing its start could take the bus name and exit, leaving no daemon.
until_true daemon_serving
"$app" -c /dev/null switch g
workspaces 'any(.[]; .name == "dyn-g" and .focused)'
ndw switch b
until_true workspaces 'all(.[]; .name != "dyn-g")' >/dev/null
workspaces 'any(.[]; .name == "dyn-b" and .window_count == 1)'
echo "Umbriel prototype passed"
