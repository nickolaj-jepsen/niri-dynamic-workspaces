#!/usr/bin/env bash
# Drive the overlay inside a nested, headless niri: clicks and keys in, screenshots and state out.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(dirname "$here")
run_dir=${NDW_E2E_DIR:-${XDG_RUNTIME_DIR:-/tmp}/ndw-e2e}
out_dir=${NDW_E2E_OUT:-$repo/e2e/out}
env_file=$run_dir/env
config_file=$run_dir/config/niri-dynamic-workspaces/config.toml
app_id=dev.nickolaj.niri-dynamic-workspaces.E2e
bin=${NDW_BIN:-$repo/target/debug/niri-dynamic-workspaces}

die() { echo "harness: $*" >&2; exit 1; }

wait_for() {
    local timeout=$1 deadline
    shift
    deadline=$((SECONDS + timeout))
    until "$@" >/dev/null 2>&1; do
        ((SECONDS < deadline)) || return 1
        sleep 0.1
    done
}

# niri colours its log even when redirected.
log_value() {
    sed -e 's/\x1b\[[0-9;]*m//g' "$run_dir/niri.log" | sed -n "s/.*$1//p" | tail -1
}

in_env() {
    [[ -f $env_file ]] || die "not started (run '$0 start')"
    # shellcheck disable=SC1090
    (. "$env_file"; exec "$@")
}

# Card centres for the default qwerty layout on cage's 1272x688 output; re-read them off a 'shot' if metrics change.
row_for_key() {
    case $1 in
    [0-9]) echo "202 170 1234567890" ;;
    [qwertyuiop]) echo "300 219 qwertyuiop" ;;
    [asdfghjkl]) echo "398 243 asdfghjkl" ;;
    [zxcvbnm]) echo "496 292 zxcvbnm" ;;
    *) return 1 ;;
    esac
}

key_position() {
    local spec y x0 keys rest
    spec=$(row_for_key "$1") || die "no such key: $1"
    read -r y x0 keys <<<"$spec"
    rest=${keys%%"$1"*}
    echo "$((x0 + 98 * ${#rest})) $y"
}

# static_position <i> [n]: the i-th of n cards in the static row, which is centred above the number row.
static_position() {
    echo "$((636 + 98 * ($1 - 1) - 49 * (${2:-1} - 1))) 95"
}

mode_position() {
    case $1 in
    switch) echo "546 618" ;;
    delete) echo "613 618" ;;
    move) echo "702 618" ;;
    *) die "no such mode: $1" ;;
    esac
}

# zwlr_virtual_pointer only moves relatively, so warp to the origin first.
move_to() {
    in_env wlrctl pointer move -5000 -5000
    in_env wlrctl pointer move "$1" "$2"
}

click_at() {
    move_to "$1" "$2"
    in_env wlrctl pointer click left
}

# wtype numbers keysyms 1.. in order of first use, and the niri inside cage reads the numbers as evdev
# codes through its own layout; release-only fillers put each pressed keysym on its code.
code_sym() { printf 'U%X' $((0x4E00 + $1)); }

# press_codes <code>[+<code>...] [hold-ms]
press_codes() {
    local codes c i max=0 args=()
    [[ -f $env_file ]] || die "not started (run '$0 start')"
    IFS=+ read -ra codes <<<"$1"
    for c in "${codes[@]}"; do max=$((c > max ? c : max)); done
    # niri binds cage's keyboard only once the session's first wtype creates it; keys sent before are lost.
    args+=(-s 300)
    for ((c = 1; c <= max; c++)); do args+=(-p "$(code_sym "$c")"); done
    for c in "${codes[@]}"; do args+=(-P "$(code_sym "$c")"); done
    if [[ -n ${2:-} ]]; then args+=(-s "$2"); fi
    for ((i = ${#codes[@]} - 1; i >= 0; i--)); do args+=(-p "$(code_sym "${codes[i]}")"); done
    WAYLAND_DISPLAY=$(cat "$run_dir/cage.display") wtype "${args[@]}"
}

overlay_open() { in_env niri msg -j layers | jq -e 'any(.namespace == "niri-dynamic-workspaces")' >/dev/null; }
output_width() { in_env niri msg -j outputs | jq '.[].logical.width'; }
output_resized() { [[ $(output_width) != "$1" ]]; }
overlay_closed() { ! overlay_open; }
daemon_running() {
    [[ $(in_env dbus-send --session --print-reply=literal --dest=org.freedesktop.DBus \
        /org/freedesktop/DBus org.freedesktop.DBus.NameHasOwner "string:$app_id") == *true* ]]
}

start() {
    stop
    mkdir -p "$(dirname "$config_file")" "$out_dir"
    cp "${NDW_E2E_CONFIG:-$here/fixtures/config.toml}" "$config_file"
    [[ -x $bin ]] || die "no binary at $bin (cargo build, or set NDW_BIN)"
    for tool in cage niri grim wtype wlrctl jq dbus-daemon dbus-monitor dbus-test-tool ${NDW_E2E_SIZE:+wlr-randr}; do
        command -v "$tool" >/dev/null || die "missing $tool (run inside 'nix develop')"
    done

    # The overlay forwards invocations over D-Bus; a private bus keeps a host daemon from answering.
    local dbus_addr
    # The first servicedir wins: Notify starts the stub here, not the host's notification daemon.
    mkdir -p "$run_dir/services"
    cat >"$run_dir/services/org.freedesktop.Notifications.service" <<SERVICE
[D-BUS Service]
Name=org.freedesktop.Notifications
Exec=$(command -v dbus-test-tool) echo --name=org.freedesktop.Notifications
SERVICE
    # nixpkgs' dbus-daemon --session reads /etc/dbus-1/session.conf, which only NixOS has.
    # unix:dir=$run_dir would overflow the socket path limit for a long NDW_E2E_DIR.
    cat >"$run_dir/dbus.conf" <<CONF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <servicedir>$run_dir/services</servicedir>
  <standard_session_servicedirs/>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF
    # Activated services (the settings portal) inherit this environment; the host config would leak its GTK theme.
    XDG_CONFIG_HOME="$run_dir/config" \
        dbus-daemon --config-file="$run_dir/dbus.conf" --nofork --print-address \
        >"$run_dir/dbus.addr" 2>"$run_dir/dbus.log" &
    echo $! >"$run_dir/dbus.pid"
    wait_for 10 test -s "$run_dir/dbus.addr" || {
        cat "$run_dir/dbus.log" >&2
        die "session bus did not start"
    }
    dbus_addr=$(cat "$run_dir/dbus.addr")
    dbus-monitor --address "$dbus_addr" "interface='org.freedesktop.Notifications',member='Notify'" \
        >"$run_dir/notifications.log" 2>&1 &
    echo $! >"$run_dir/notifications.pid"
    # Its own NameAcquired signal, the last it gets before it becomes a monitor.
    wait_for 10 test -s "$run_dir/notifications.log" || die "notification log did not start"

    # nixpkgs' libglvnd only finds EGL vendors under /run/opengl-driver, which only NixOS has.
    env -u WAYLAND_DISPLAY -u NIRI_SOCKET \
        XDG_CONFIG_HOME="$run_dir/config" \
        DBUS_SESSION_BUS_ADDRESS="$dbus_addr" \
        ${NDW_E2E_EGL_VENDOR:+__EGL_VENDOR_LIBRARY_FILENAMES=$NDW_E2E_EGL_VENDOR} \
        UMBRIEL_SOCKET= \
        WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
        cage -- sh -c 'echo "$WAYLAND_DISPLAY" >"$0"; exec "$@"' "$run_dir/cage.display" \
        niri -c "$here/fixtures/niri.kdl" >"$run_dir/niri.log" 2>&1 &

    wait_for 30 grep -q "IPC listening on:" "$run_dir/niri.log" || {
        tail -5 "$run_dir/niri.log" >&2
        die "nested niri did not start"
    }

    # no-portals: on the private bus GTK's settings-portal lookup can stall startup for 25 s.
    cat >"$env_file" <<EOF
export XDG_CONFIG_HOME=$run_dir/config
# The app's cwd state would otherwise land in the host's state directory.
export XDG_STATE_HOME=$run_dir/state
export DBUS_SESSION_BUS_ADDRESS=$dbus_addr
export WAYLAND_DISPLAY=$(log_value "listening on Wayland socket: ")
export NIRI_SOCKET=$(log_value "IPC listening on: ")
export NDW_APP_ID=$app_id
# The nested compositor is niri; a host Umbriel socket would make auto-detection ambiguous.
unset UMBRIEL_SOCKET
export GSK_RENDERER=cairo
export GDK_DEBUG=no-portals
export GTK_THEME=${NDW_E2E_GTK_THEME-Default:dark}
export LIBGL_ALWAYS_SOFTWARE=1
EOF
    wait_for 10 in_env niri msg version || die "nested niri IPC not responding"
    if [[ -n ${NDW_E2E_SIZE:-} ]]; then
        # The headless output belongs to cage; niri follows it, less a few pixels of margin.
        local width
        width=$(output_width)
        WAYLAND_DISPLAY=$(cat "$run_dir/cage.display") \
            wlr-randr --output HEADLESS-1 --custom-mode "$NDW_E2E_SIZE" >/dev/null
        wait_for 10 output_resized "$width" || die "output did not resize to $NDW_E2E_SIZE"
    fi
    echo "$run_dir"
}

stop() {
    local pid
    # Matches cage and the niri it wraps; cage does not reap niri, and a leak holds its wayland socket.
    pkill -f "niri -c $here/fixtures/niri.kdl" 2>/dev/null || true
    for pid in "$run_dir"/*.pid; do
        [[ -f $pid ]] && kill "$(cat "$pid")" 2>/dev/null || true
    done
    rm -rf "$run_dir"
}

usage() {
    cat <<'EOF'
usage: harness.sh <command>

  start            boot a nested headless niri with an isolated config
  stop             tear it down
  app <args...>    run the overlay binary in it, wait for exit
  daemon           start the daemon in it, wait until it owns its D-Bus name
  serving          does the daemon still own its D-Bus name
  config [file]    replace its config.toml with file, or stdin
  overlay [args...]  open the overlay (default: switch) in the background, wait until it is mapped
  key <char>       click the card for a-z / 0-9
  hover <char>     move the pointer onto that card, which previews it
  static <i> [n]   click the i-th of n cards in the static row
  mode <name>      click switch | delete | move, wait for the new grid
  click <x> <y>    click anywhere
  type <args...>   press keys with wtype (c, -M ctrl -k c, ...)
  press <codes> [ms]  press evdev codes through niri's layout (46 = c, 29+46 = Ctrl+c), held ms
  escape           dismiss the overlay
  open | closed    is the overlay mapped / wait until it is not
  state            workspaces as JSON
  notifications    summary and body of each desktop notification so far, a line each
  shot [name]      screenshot to e2e/out/<name>.png
  run <cmd...>     run any command against the nested session
  logs [n]         tail the bus, compositor and overlay logs
EOF
}

cmd=${1:-help}
shift || true
case $cmd in
start)   start ;;
stop)    stop ;;
run)     in_env "$@" ;;
app)     in_env "$bin" "$@" ;;
daemon)  # The sh -c records the daemon's own pid for stop; $! would be in_env's subshell.
         in_env sh -c 'echo $$ >"$0"; exec "$@"' "$run_dir/daemon.pid" "$bin" daemon >>"$run_dir/app.log" 2>&1 &
         wait_for 15 daemon_running || die "daemon did not start" ;;
serving) daemon_running ;;
config)  [[ -f $env_file ]] || die "not started (run '$0 start')"
         # Written aside and renamed, so a running daemon never reads half a file.
         cat "${1:--}" >"$config_file.new" && mv "$config_file.new" "$config_file" ;;
overlay) in_env "$bin" "${@:-switch}" >>"$run_dir/app.log" 2>&1 &
         wait_for 15 overlay_open || die "overlay did not open"
         # Mapped is not yet laid out; an early click can miss the widget it aims at.
         sleep 0.5 ;;
type)    # niri resends a virtual keyboard's keymap only when it changes, so a new client would read a
         # repeated call's keycodes with the compositor's keymap; an F24 first, which the overlay ignores, changes it.
         in_env wtype -k F24 && in_env wtype "$@" ;;
press)   press_codes "$1" "${2:-}" ;;
escape)  in_env wtype -k Escape ;;
click)   click_at "$1" "$2" ;;
key)     click_at $(key_position "$1") ;;
hover)   move_to $(key_position "$1") ;;
static)  click_at $(static_position "$1" "${2:-1}") ;;
mode)    click_at $(mode_position "$1")
         # The rebuilt grid is not yet laid out; an early click can miss.
         sleep 0.5 ;;
shot)    in_env grim "$out_dir/${1:-shot}.png" && echo "$out_dir/${1:-shot}.png" ;;
state)   in_env niri msg -j workspaces ;;
# Notify's strings are the app name, the icon, the summary and the body.
notifications)
         awk '/member=Notify/ { n = 0 } /^   string "/ && ++n > 2 { sub(/^   string "/, ""); sub(/"$/, ""); print }' \
             "$run_dir/notifications.log" ;;
open)    overlay_open ;;
closed)  wait_for "${1:-10}" overlay_closed || die "overlay stayed open" ;;
logs)    tail -n "${1:-20}" "$run_dir"/{dbus,niri,app}.log ;;
*)       usage ;;
esac
