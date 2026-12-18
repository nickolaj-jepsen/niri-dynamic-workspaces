# What every compositor backend must do, whatever its workspaces are underneath.
# Sourced by each compositor's suite, which runs every scenario in a fresh session.
# shellcheck shell=bash
#
# The sourcing suite defines, for the dynamic workspace on a key (a-z, 0-9):
#   wm_app <args...>    run the app with the config wm_config wrote, wait for exit
#   wm_config           replace that config with stdin
#   wm_daemon           start the daemon, wait until it answers
#   wm_scratch          print a directory that lives as long as the session
#   wm_has <key>        does the key have a workspace
#   wm_focused_key      print the focused workspace's key; nothing on any other workspace
#   wm_apps_on <key>    print the app ids of its windows on one line, in column order
#   wm_focused_app      print the focused window's app id
#   wm_window <app-id>  open a window on the focused workspace, wait until it has focus
#
# A workspace that was deleted is gone for wm_has even if the compositor keeps an empty one around.
# Never switch to the workspace that already has focus: niri's fixture jumps back to the previous one.

# shellcheck disable=SC2034
scenarios=(
    create_and_come_back
    delete_focused_workspace
    delete_background_workspace
    rename_keeps_the_workspace
    move_window_creates_and_follows
    programs_open_in_order
    missing_program_is_named
    cwd_is_recorded_until_delete
    hooks_get_the_recorded_directory
    list_prints_live_workspaces
    daemon_removes_empty_workspaces
)

# within <secs> <cmd...>: retry until it succeeds; compositors act after the app returns.
within() {
    local deadline=$((SECONDS + $1))
    shift
    until "$@"; do
        ((SECONDS < deadline)) || return 1
        sleep 0.1
    done
}
gone() { ! wm_has "$1"; }
focused_key_is() { [[ $(wm_focused_key) == "$1" ]]; }
focused_app_is() { [[ $(wm_focused_app) == "$1" ]]; }
apps_are() { [[ $(wm_apps_on "$1") == "$2" ]]; }

# configure: stdin as the config, plus hooks that log the names they get.
configure() {
    local dir
    dir=$(wm_scratch) && {
        cat
        printf "\n[hooks]\n"
        printf "%s = ['echo \"\$NDW_WORKSPACE_NAME\" >>\"%s\"']\n" \
            on_create "$dir/created" on_delete "$dir/deleted"
    } | wm_config
}
# hooks_got <created|deleted> <name...>: exactly these workspaces so far, in order.
hooks_got() {
    local log
    log=$(wm_scratch)/$1
    shift
    [[ $(cat "$log" 2>/dev/null) == "$(printf '%s\n' "$@")" ]]
}

scenario_create_and_come_back() {
    configure </dev/null && wm_app switch a || return 1
    within 5 focused_key_is a && wm_window one && wm_app switch b || return 1
    within 5 focused_key_is b && apps_are b "" && wm_app switch a || return 1
    within 5 focused_key_is a && apps_are a one && wm_has b || return 1
    # Coming back creates nothing.
    within 5 hooks_got created dyn-a dyn-b
}

scenario_delete_focused_workspace() {
    configure </dev/null && wm_app switch a && wm_window kept || return 1
    wm_app switch b && wm_window closed && wm_app delete b || return 1
    within 5 gone b && apps_are a kept && within 5 hooks_got deleted dyn-b || return 1
    # The key is free: it creates an empty workspace again.
    wm_app switch b && within 5 focused_key_is b && apps_are b "" || return 1
    within 5 hooks_got created dyn-a dyn-b dyn-b
}

scenario_delete_background_workspace() {
    configure </dev/null && wm_app switch a && wm_window closed || return 1
    wm_app switch b && wm_window kept && wm_app delete a || return 1
    within 5 gone a && focused_key_is b && apps_are b kept && focused_app_is kept || return 1
    within 5 hooks_got deleted dyn-a
}

scenario_rename_keeps_the_workspace() {
    configure </dev/null && wm_app switch a && wm_window one || return 1
    wm_app rename a 'My Project' || return 1
    within 5 wm_has a && focused_key_is a && apps_are a one || return 1
    # The key still finds it, and its hooks learn the title.
    wm_app switch b && within 5 focused_key_is b && wm_app switch a || return 1
    within 5 focused_key_is a && wm_app delete a && within 5 gone a || return 1
    within 5 hooks_got deleted 'dyn-a My Project' && hooks_got created dyn-a dyn-b
}

scenario_move_window_creates_and_follows() {
    configure </dev/null && wm_app switch a && wm_window one && wm_window two || return 1
    wm_app move-window b --no-follow && within 5 apps_are b two || return 1
    within 5 focused_app_is one && focused_key_is a && apps_are a one || return 1
    within 5 hooks_got created dyn-a dyn-b || return 1
    wm_app move-window c && within 5 apps_are c one || return 1
    within 5 focused_key_is c && within 5 focused_app_is one && apps_are a ""
}

# The first program's window opens last, so the order it opens in is not the one asked for.
scenario_programs_open_in_order() {
    configure <<'CONFIG' || return 1
[workspace.p]
programs = [
    "sh -c 'sleep 1; exec foot --app-id slow sleep 60'",
    "foot --app-id quick sleep 60",
]
CONFIG
    wm_app switch p && within 5 focused_key_is p && within 5 apps_are p "slow quick"
}

# Only after the wait for its window, and a program that merely opens none is not named.
scenario_missing_program_is_named() {
    local err
    configure <<'CONFIG' || return 1
[workspace.p]
programs = ["no-such-program -x", "true"]
CONFIG
    err=$(wm_app switch p 2>&1 >/dev/null) && wm_has p || return 1
    [[ $err == *"warning: 'no-such-program' opened no window on 'dyn-p' and was not found"* ]]
}

scenario_cwd_is_recorded_until_delete() {
    local dir template
    dir="$(wm_scratch)/my project"
    mkdir "$dir" || return 1
    template="[template.project]
programs = [\"foot sleep 60\"]
cwd = \"$dir\""
    configure <<<"$template

[workspace.p]
template = \"project\"" || return 1
    wm_app switch p && [[ $(wm_app cwd) == "$dir" && $(wm_app cwd p) == "$dir" ]] || return 1
    wm_app rename p Title && [[ $(wm_app cwd p) == "$dir" ]] || return 1
    wm_app delete p && within 5 gone p || return 1
    # The next workspace on the key does not inherit it.
    configure </dev/null && wm_app switch p && within 5 focused_key_is p || return 1
    ! wm_app cwd p
}

scenario_hooks_get_the_recorded_directory() {
    local log dir hook
    log=$(wm_scratch)
    dir="$log/my project"
    hook="['echo \"\$NDW_WORKSPACE_KEY=\$NDW_CWD\" >>\"$log/"
    mkdir "$dir" && wm_config <<CONFIG || return 1
[general]
auto_delete_empty = true

[template.project]
programs = ["foot --app-id project sleep 60"]
cwd = "$dir"

[workspace.p]
template = "project"

[hooks]
on_create = ${hook}created"']
on_delete = ${hook}deleted"']
CONFIG
    wm_app switch p && wm_app delete p && within 5 gone p || return 1
    within 5 hooks_got created "p=$dir" && within 5 hooks_got deleted "p=$dir" || return 1
    wm_app switch p && within 5 focused_app_is project && wm_daemon || return 1
    # A moved window leaves p to the daemon's cleanup; b has no directory.
    wm_app move-window b && within 15 gone p || return 1
    within 5 hooks_got created "p=$dir" "p=$dir" b= && within 5 hooks_got deleted "p=$dir" "p=$dir"
}

# listed <jq-filter>: the filter holds for `list --json`.
listed() { wm_app list --json | jq -e "$@" >/dev/null; }

scenario_list_prints_live_workspaces() {
    local dir
    dir="$(wm_scratch)/listed" && mkdir "$dir" || return 1
    configure <<CONFIG || return 1
[workspace.q]
name = "Named"

[workspace.p]
template = "project"

[template.project]
programs = ["true"]
cwd = "$dir"
CONFIG
    [[ $(wm_app list --json) == "[]" && -z $(wm_app list) ]] || return 1
    # Not in keyboard order, which is p's row before a's.
    wm_app switch a --title 'My Project' && wm_window one && wm_window two || return 1
    wm_app switch p && within 5 focused_key_is p && wm_app switch q || return 1
    within 5 focused_key_is q || return 1
    [[ $(wm_app list) == $'q\tNamed\np\tdyn-p\na\tMy Project' ]] || return 1
    within 5 listed --arg dir "$dir" '
        map(.key) == ["q", "p", "a"]
        and (.[0] | .name == "dyn-q" and .title == "Named" and .focused and .active and .cwd == null)
        and (.[1] | .title == null and .cwd == $dir and .windows == 0 and (.focused | not))
        and (.[2] | .name == "dyn-a My Project" and .title == "My Project" and .windows == 2)
        and all(.[]; (.output | type) == "string" and .urgent == false)' || return 1
    wm_app delete a && within 5 listed 'map(.key) == ["q", "p"]'
}

scenario_daemon_removes_empty_workspaces() {
    configure <<<$'[general]\nauto_delete_empty = true' && wm_daemon || return 1
    wm_app switch a && wm_window one || return 1
    wm_app switch b && within 5 focused_key_is b && wm_app switch c || return 1
    within 15 gone b && within 5 hooks_got deleted dyn-b || return 1
    # One has a window, the other has the focus.
    wm_has a && apps_are a one && wm_has c && focused_key_is c
}
