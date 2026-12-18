# Experimental Umbriel support

The same binary and config work on Umbriel. The app detects the compositor by
its IPC socket; pass `--compositor umbriel` or `--compositor niri` if both sockets
are reachable (for example in a nested session). Niri needs no migration.

For existing Umbriel workspaces, map keys to exact, case-sensitive names with
`[workspace.KEY]` and `static = "NAME"` in your niri-dynamic-workspaces config.
The overlay can also show and switch to the workspaces on the current output
without any mappings.

## Enable dynamic keys

Umbriel has no native IPC action to create a named workspace. This backend
declares them in a file it owns, which Umbriel includes. Add the file to your
Umbriel config (or add the path to your existing `[include.optional]` list):

```toml
[include.optional]
files = ["$XDG_RUNTIME_DIR/niri-dynamic-workspaces/umbriel.toml"]
```

The app makes the file when it first creates a workspace; nothing has to
exist beforehand. It replaces only that file, reloads Umbriel, and checks that
the expected workspace appeared before launching programs. The workflow
requires Umbriel's dynamic inventory on the output where you create workspaces
(`workspaces = "dynamic"`, the default).

The file records which run of the compositor wrote it. A restarted Umbriel
loads the rules its last run left, and the app's next call (the daemon
starting, or the first keybind) clears them, so each key creates its workspace
again. Restarting the workspace app alone clears nothing.

To keep the file elsewhere, set `NDW_UMBRIEL_INCLUDE` to an absolute path and
include that path instead. Umbriel and everything that runs the app must see
the same value, so set it where the session's environment is set. A second
Umbriel in the same login (a nested one, say) needs its own file this way.
The app refuses to touch a file it did not write, and rewrites one it did, so
do not point the variable at your main config or a file you edit.

For example, in Umbriel's `[keybinds]`:

```toml
[keybinds]
"Mod+D" = "spawn niri-dynamic-workspaces"
"Mod+Ctrl+D" = "spawn niri-dynamic-workspaces delete"
"Mod+Shift+D" = "spawn niri-dynamic-workspaces move-window"
```

## Scratchpads

`[workspace.KEY]` with `scratchpad = "NAME"` gives a scratchpad a key in the
overlay. Umbriel still owns it: define it, and the window rules that fill it,
in your Umbriel config.

```toml
[[scratchpad]]
name = "git"
spawn_when_empty = "smerge"
hide_when_empty = true
```

## Working directories

Templates work here too, `cwd` included: the path is kept in this app's include
next to the title, and `cwd` and `list --json` read it back as on Niri, from any
shell in the session. Hooks get it as `NDW_CWD`. A restarted Umbriel starts
without directories, just as it starts without workspace titles.

## Prototype limits

- One dynamic key identifies one workspace across all outputs. It is created on
  the current output and is switched to in place; `--here` or the Alt variant
  pulls it to the current output first. Umbriel's own `cross_output_switch =
  "pull"` applies here too, and makes every switch pull. A workspace follows
  its output when that is unplugged and returns with it.
- Rename and template titles appear in this app's overlay and `list` only.
  Umbriel shows the stable native name (e.g. `dyn-a`): changing the rule's name
  would create a new workspace rather than retitle the old one.
- Delete works on app-owned workspaces only. As on Niri it asks the windows
  to close first, and keeps the workspace when one stays open. Deleting the
  workspace you are on returns to the previous one on that output. The daemon's
  `auto_delete_empty` cleanup likewise leaves workspaces declared in your own
  Umbriel config alone.
- Deleting a workspace while a program is still starting does not stop the
  program. Its window brings the workspace back, without its title and directory.
  It is app-owned all the same: you can switch to, rename or delete it. Deleting
  it runs no `on_delete` hooks again, unless you switched to or renamed it first.
  The same goes for any workspace with the prefix and a key as its name that no
  Umbriel config declares, such as one from `workspace-switch dyn-x --create`.
- Programs use Umbriel's `spawn` action, whose launch activation token opens a
  program's first window on the new workspace even after you switch away. A
  program that hands over to a running instance can lose the token; its window
  then stays where it opens.
- When a new workspace starts two or more programs, their columns are put in
  list order as on Niri, for up to 15 seconds and only while you are on the
  workspace. Only the `scrolling` layout is ordered.
- A program that is not installed is reported as on Niri, after the same 15
  seconds. Without a daemon, `switch` keeps running until then.
- Umbriel's move actions name no window, so the app focuses the window it
  checked right before moving it. The overlay rejects the move if another
  window has been focused since it opened.

It needs Umbriel 1.0 or later, where named workspaces are global. The prototype
was tested on Umbriel 1.1.0, the version the `umbriel` dev shell builds for
`just e2e-umbriel`.
