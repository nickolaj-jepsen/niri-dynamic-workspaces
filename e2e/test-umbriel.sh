#!/usr/bin/env bash
# One isolated headless Umbriel, with its own runtime directory and D-Bus.
# First a run of checks in one session, then every scenario in a fresh one each.
# Arguments name the scenarios to run instead of everything.
set -euo pipefail
cd "$(dirname "$0")/.."
app=$(realpath "${NDW_BIN:-target/debug/niri-dynamic-workspaces}")
for tool in umbriel foot jq wtype wlrctl dbus-run-session dbus-send; do command -v "$tool" >/dev/null; done
[[ -x $app ]]

# shellcheck source=e2e/scenarios.sh
. e2e/scenarios.sh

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
    exec dbus-run-session --config-file="$run/dbus.conf" -- "$BASH" e2e/test-umbriel.sh --private-bus "$run" "$@"
fi

run=$2
shift 2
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
CONFIG
cat > "$run/pads.toml" <<'CONFIG'
[workspace.t]
scratchpad = "ndw-pad"

[workspace.x]
scratchpad = "missing"
CONFIG
mkdir -p "$run/project dir"

start() {
    # Umbriel renders with GLES only, which without a GPU, as in CI, takes Mesa's software renderer.
    env -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$run/no-system-bus" \
        ${NDW_E2E_EGL_VENDOR:+__EGL_VENDOR_LIBRARY_FILENAMES=$NDW_E2E_EGL_VENDOR} \
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_HEADLESS_OUTPUTS=2 WLR_RENDERER_FORCE_SOFTWARE=1 \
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
# A call racing the daemon's start could take its bus name and exit, so wait for the name,
# which carries a per-socket Umbriel suffix.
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

# What scenarios.sh needs. A deleted workspace lingers, undeclared, while a launch token reserves it.
wm_app() { "$app" -c "$run/scenario.toml" "$@"; }
wm_config() { cat >"$run/scenario.toml"; }
wm_daemon() {
    wm_app daemon >"$run/daemon.log" 2>&1 & daemon=$!
    until_true daemon_serving
}
wm_scratch() { mkdir -p "$run/scratch" && echo "$run/scratch"; }
wm_has() {
    workspaces --arg name "dyn-$1" \
        'any(.[]; .name == $name and (.persistent or .active or .window_count > 0))' >/dev/null
}
wm_focused_key() { workspaces -r '.[] | select(.focused).name | capture("^dyn-(?<k>.)$").k' || true; }
wm_apps_on() {
    local id
    id=$(workspaces -r --arg name "dyn-$1" '.[] | select(.name == $name).id') || return 0
    windows -r --arg id "$id" '[.[] | select(.workspace == $id)] | sort_by(.column) | map(.app_id) | join(" ")'
}
wm_focused_app() { umbriel focused-window --json | jq -r '.app_id // empty'; }
wm_window() {
    foot --app-id "$1" sleep 60 >/dev/null 2>&1 &
    within 5 focused_app_is "$1"
}

# fresh_session: nothing of the last one survives, as with a new login.
fresh_session() {
    local pid
    for pid in "${daemon:-}" "${server:-}"; do
        [[ -z $pid ]] || { kill "$pid" && wait "$pid" || true; }
    done 2>/dev/null
    daemon='' server=''
    rm -rf "$run"/{scratch,state,niri-dynamic-workspaces}
    start
}

run_scenarios() {
    local name failed=0
    for name in "$@"; do
        fresh_session
        if "scenario_$name" >"$run/$name.log" 2>&1; then
            echo "ok - $name"
        else
            echo "not ok - $name"
            tail -20 "$run/$name.log"
            failed=1
        fi
    done
    return "$failed"
}

# What only Umbriel does, as scenarios with a compositor of their own.
umbriel_scenarios=(
    same_app_columns_keep_their_order
    builtin_scratchpad_needs_no_config
    move_takes_the_window_under_the_overlay
    move_leaves_the_window_behind_a_scratchpad
    move_to_a_key_lingering_elsewhere
    delete_elsewhere_pulls_nothing
    cleanup_keeps_a_workspace_shown_meanwhile
    late_window_leaves_a_usable_workspace
    own_workspaces_are_not_deletable
    empty_scratchpad_opens_over_a_window
    scratchpad_key_undoes_the_preview
    ask_form_takes_the_keyboard
    daemon_starts_without_an_output
    hook_output_is_discarded
)

window_id() { windows -r --arg app "$1" '.[] | select(.app_id == $app).id'; }
output_of() { workspaces -r --arg name "dyn-$1" '.[] | select(.name == $name).output'; }
focused_output() { workspaces -r '.[] | select(.focused).output'; }
output_is_not() { [[ $(focused_output) != "$1" ]]; }
next_output() {
    local from
    from=$(focused_output)
    umbriel msg output-focus-next && within 5 output_is_not "$from"
}
pad_holds() { windows --arg app "$1" 'any(.[]; .app_id == $app and .scratchpad != "")' >/dev/null; }
# open_overlay <args...>: wtype keeps a keyboard on the seat while GTK binds it.
open_overlay() {
    wtype -k F24 -s 20000 & keyboard=$!
    wm_app "$@" & overlay=$!
    within 5 layer_focused
}
press() { wtype -s 100 "$1" -s 100 && within 5 process_exited "$overlay"; }

scenario_same_app_columns_keep_their_order() {
    configure <<'CONFIG' || return 1
[workspace.p]
programs = [
    "foot --app-id same --title {a,b} sleep 60",
    "sh -c 'sleep 1; exec foot --app-id same --title second sleep 60'",
]
CONFIG
    # Returns once the columns are ordered. The braces are no shell's to expand.
    wm_app switch p && within 5 apps_are p "same same" || return 1
    [[ $(windows -r 'sort_by(.column) | map(.title) | join(" ")') == "{a,b} second" ]]
}

# Umbriel has a scratchpad named `default` until its config names any.
scenario_builtin_scratchpad_needs_no_config() {
    sed '/^\[\[scratchpad\]\]/,/^spawn_when_empty/d' "$run/umbriel.toml" >"$run/no-pads.toml"
    umbriel config-replace "$run/no-pads.toml" || return 1
    configure <<<$'[workspace.t]\nscratchpad = "default"' && wm_app switch a && wm_window one || return 1
    wm_app move-window t && within 5 pad_holds one && wm_app switch t
}

scenario_move_takes_the_window_under_the_overlay() {
    configure </dev/null && wm_app switch a && wm_window elsewhere && next_output || return 1
    wm_app switch b && wm_window here || return 1
    # The last focused window is on the output without the pointer.
    umbriel msg window-focus "$(window_id elsewhere)" || return 1
    open_overlay move-window && press c || return 1
    within 5 apps_are c here && apps_are a elsewhere
}

scenario_move_leaves_the_window_behind_a_scratchpad() {
    configure <<<$'[workspace.t]\nscratchpad = "ndw-pad"' && wm_app switch a && wm_window behind || return 1
    wm_app switch t && within 5 pad_has_keyboard || return 1
    ! wm_app move-window t && apps_are a behind || return 1
    # Onto a workspace it moves like any other window.
    wm_app move-window b && within 5 apps_are b ndw-pad && apps_are a behind
}

scenario_move_to_a_key_lingering_elsewhere() {
    configure <<<$'[workspace.l]\nprograms = ["true"]' && wm_app switch l && wm_app delete l || return 1
    # Umbriel keeps it for the launch that opened no window.
    workspaces 'any(.[]; .name == "dyn-l")' && next_output || return 1
    wm_app switch b && wm_window moved && wm_app move-window l --no-follow || return 1
    within 5 apps_are l moved && focused_key_is b && within 5 hooks_got created dyn-l dyn-b dyn-l
}

scenario_delete_elsewhere_pulls_nothing() {
    local home
    umbriel config set workspaces.cross_output_switch '"pull"' || return 1
    configure </dev/null && wm_app switch c && wm_window kept && wm_app switch b || return 1
    home=$(output_of c) && next_output && wm_app delete b || return 1
    gone b && [[ $(output_of c) == "$home" ]] && output_is_not "$home"
}

include_awaited() { grep -q -- "-> FLOCK .*:$(stat -c %i "${include%.toml}.ndw-lock") " /proc/locks; }
scenario_cleanup_keeps_a_workspace_shown_meanwhile() {
    configure <<<$'[general]\nauto_delete_empty = true' && wm_app switch a && wm_app switch b || return 1
    # Hold the cleanup between listing dyn-a and removing it.
    exec 9>"${include%.toml}.ndw-lock" && flock 9 || return 1
    wm_daemon 9>&- && within 15 include_awaited || return 1
    # Closing it is not enough: the daemon's subshell has a copy.
    umbriel msg workspace-switch dyn-a && flock -u 9 && exec 9>&- || return 1
    within 15 gone b && wm_has a && focused_key_is a && within 5 hooks_got deleted dyn-b
}

# late_window <key>: delete its workspace before its slow program opens a window there.
late_window() {
    wm_app switch "$1" && wm_app delete "$1" && gone "$1" && wm_app switch a && within 10 apps_are "$1" late
}
scenario_late_window_leaves_a_usable_workspace() {
    configure <<'CONFIG' && wm_app switch a && wm_window kept || return 1
[workspace.l]
programs = ["sh -c 'sleep 2; exec foot --app-id late sleep 60'"]
CONFIG
    late_window l && wm_app delete l && within 5 gone l || return 1
    focused_key_is a && apps_are a kept || return 1
    # From the workspace itself, which Umbriel keeps while it is shown.
    late_window l && umbriel msg workspace-switch dyn-l && wm_app delete l || return 1
    within 5 gone l && focused_key_is a || return 1
    # Renamed or switched to, it belongs to the app again and outlives its window.
    late_window l && wm_app rename l Back && [[ $(wm_apps_on l) == late ]] || return 1
    workspaces 'any(.[]; .name == "dyn-l" and .persistent)' && wm_app delete l || return 1
    late_window l && wm_app switch l && within 5 focused_app_is late || return 1
    workspaces 'any(.[]; .name == "dyn-l" and .persistent)' && wm_app delete l && within 5 gone l || return 1
    # Once per deleted workspace, not again for what the window brought back.
    hooks_got deleted dyn-l dyn-l dyn-l 'dyn-l Back' dyn-l dyn-l
}

scenario_own_workspaces_are_not_deletable() {
    local key
    {
        cat "$run/umbriel.toml"
        printf '[[workspace]]\nname = "%s"\n' dyn-x dyn-y
        echo 'persistent = false'
    } >"$run/own.toml"
    umbriel config-replace "$run/own.toml" || return 1
    configure </dev/null && umbriel msg workspace-switch dyn-x && wm_window one || return 1
    umbriel msg workspace-switch dyn-y && wm_window two || return 1
    for key in x y; do
        ! wm_app delete "$key" && ! wm_app rename "$key" Mine && wm_app switch "$key" || return 1
    done
    apps_are x one && apps_are y two && [[ ! -s $include ]]
}

scenario_empty_scratchpad_opens_over_a_window() {
    configure <<'CONFIG' && wm_app switch a && wm_window one || return 1
[workspace.t]
scratchpad = "ndw-pad"
[workspace.x]
scratchpad = "missing"
CONFIG
    # An unknown one leaves the overlay open, still taking keys.
    open_overlay switch && wtype -s 100 x -s 500 && layer_focused || return 1
    press t && within 5 pad_shown true && within 5 pad_has_keyboard
}

scenario_scratchpad_key_undoes_the_preview() {
    local x y
    configure <<<$'[workspace.t]\nscratchpad = "ndw-pad"' && wm_app switch a && wm_window one || return 1
    wm_app switch b && wm_window two && wm_app switch t && within 5 pad_shown true || return 1
    wm_app switch t && within 5 pad_shown false && open_overlay switch || return 1
    # Sweep the cards until one previews the other workspace.
    for ((y = 200; y < 600; y += 40)); do
        for ((x = 100; x < 1200; x += 40)); do
            wlrctl pointer move -5000 -5000 && wlrctl pointer move "$x" "$y" || return 1
            ! focused_key_is a || break 2
        done
    done
    focused_key_is a && press t || return 1
    within 5 pad_shown true && focused_key_is b && within 5 pad_has_keyboard
}

scenario_ask_form_takes_the_keyboard() {
    configure <<'CONFIG' || return 1
[template.note]
programs = ["true"]
[template.note.variables.topic]
name = "Topic"
CONFIG
    open_overlay switch p --ask --template note || return 1
    wtype -s 100 groceries -k Return -s 100 && within 5 process_exited "$overlay" || return 1
    focused_key_is p && within 5 hooks_got created 'dyn-p groceries'
}

scenario_daemon_starts_without_an_output() {
    local output outputs
    configure </dev/null && wm_app switch a && wm_window one || return 1
    outputs=$(workspaces -r '[.[].output] | unique[]')
    for output in $outputs; do umbriel msg output-disable "$output" || return 1; done
    workspaces 'any(.[]; .name == "dyn-a" and .output == null)' || return 1
    # Under its Umbriel name: it did not take the session for niri's.
    wm_daemon || return 1
    for output in $outputs; do umbriel msg output-enable "$output" || return 1; done
    wm_app switch b && within 5 focused_key_is b && wm_app switch a && within 5 focused_app_is one
}

scenario_hook_output_is_discarded() {
    wm_config <<'CONFIG' || return 1
[hooks]
on_create = ['''echo "hook-$((1 + 1))"; echo "hook-$((1 + 1))" >&2; touch "$XDG_RUNTIME_DIR/hook-ran"''']
CONFIG
    wm_app switch a && within 5 test -e "$run/hook-ran" || return 1
    # Umbriel logs the command as written, so only the output has the sum.
    ! grep hook-2 "$run/compositor.log"
}

if (($#)); then
    run_scenarios "$@"
    exit
fi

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

ndw move-window b --no-follow
workspaces --arg id "$id" 'any(.[]; .id == $id and .focused) and any(.[]; .name == "dyn-b" and .window_count == 1)'
ndw delete a
workspaces --arg baseline "$baseline" 'all(.[]; .name != "dyn-a") and any(.[]; .id == $baseline)'
# A retired workspace leaves no directory behind for the next one on its key.
ndw switch a --template plain
if ndw cwd >/dev/null 2>&1; then echo "A recreated workspace must not inherit a cwd" >&2; exit 1; fi
ndw delete a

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

run_scenarios "${umbriel_scenarios[@]}" "${scenarios[@]}"
echo "Umbriel prototype passed"
