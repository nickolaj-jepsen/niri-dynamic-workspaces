# niri-dynamic-workspaces

A keyboard-driven workspace switcher for the [niri](https://github.com/YaLTeR/niri)
Wayland compositor. A keybind shows your workspaces on a keyboard-shaped grid;
press a letter or digit to switch to that workspace, or to create it and launch
its programs. The same overlay deletes workspaces and moves the focused window.
[Experimental Umbriel support](docs/umbriel.md) uses the same overlay and config.

![The overlay, in the fireproof theme, over an editor and two terminals](docs/readme.png)

## Install

### Nix (flake)

```nix
# flake.nix inputs
niri-dynamic-workspaces.url = "github:nickolaj-jepsen/niri-dynamic-workspaces";
```

Build directly:

```bash
nix build github:nickolaj-jepsen/niri-dynamic-workspaces
nix run github:nickolaj-jepsen/niri-dynamic-workspaces
```

### Home Manager module

```nix
# Add to your Home Manager imports
imports = [ inputs.niri-dynamic-workspaces.homeModules.default ];

# Enable
programs.niri-dynamic-workspaces = {
  enable = true;
  keybind = "Mod+D";              # default — open switcher (null to skip)
  deleteKeybind = "Mod+Ctrl+D";  # default — open delete overlay (null to skip)
  moveWindowKeybind = "Mod+Shift+D"; # default — open move-window overlay (null to skip)
  daemon = true;                  # default — start daemon at login
  settings = {
    general.workspace_prefix = "dyn-";
  };
  checkConfig = true;             # default — fail the build on config problems
  # Optional: a theme file, written next to the config and selected for you
  themeCss = ''
    window { --accent: #89b4fa; }
  '';
};
```

The module installs the package (`package` picks another build), writes the
config file from `settings` (the keys under [Configuration](#configuration)) and
runs the daemon. Building the config file runs `niri-dynamic-workspaces check`
on it, so a config error or warning, such as a misspelled key, fails
`home-manager switch` and names the problem. `checkConfig = false` skips the
check, for example to keep a config that a newer version warns about.

The keybinds go into `programs.niri.settings.binds` when the Home Manager module
from [sodiboo/niri-flake](https://github.com/sodiboo/niri-flake) is loaded
(niri-flake's NixOS module loads it for you). Set a keybind to `null` to skip
it. If niri-flake is loaded but you write `config.kdl` yourself, set all three
to `null`: any bind makes niri-flake generate the whole file.

Without niri-flake, with Home Manager's own `wayland.windowManager.niri`, or
with niri-flake's raw `programs.niri.config` (which overrides `settings`), the
binds never reach niri; add the ones from [Keybinds](#keybinds) yourself.

### Cargo

Requires GTK 4.16 and GLib 2.80 or newer (the stylesheet uses CSS custom properties and `color-mix()`), gtk4-layer-shell, pkg-config development headers, and Rust 1.93 or newer.

```bash
cargo install --locked niri-dynamic-workspaces
```

### Keybinds

Add the three modes to the `binds` block of niri's `config.kdl`:

```kdl
binds {
    Mod+D hotkey-overlay-title="Open Workspace Switcher" { spawn "niri-dynamic-workspaces"; }
    Mod+Ctrl+D hotkey-overlay-title="Delete Workspace" { spawn "niri-dynamic-workspaces" "delete"; }
    Mod+Shift+D hotkey-overlay-title="Move Window to Workspace" { spawn "niri-dynamic-workspaces" "move-window"; }
}
```

niri's default config already binds Mod+D to fuzzel, and niri refuses a config
with duplicate keybinds, so remove that line or pick another key. For a faster
overlay, also start the daemon at login (see [Daemon mode](#daemon-mode)).

## Configuration

Config file: `~/.config/niri-dynamic-workspaces/config.toml`

All fields are optional with sensible defaults. Unknown or misspelled keys are
ignored and reported as warnings (see [Troubleshooting](#troubleshooting)).

```toml
[general]
workspace_prefix = "dyn-"          # prefix for dynamic workspace names; an empty
                                   # one falls back to "dyn-"
default_programs = []              # launched when creating any new workspace,
                                   # e.g. ["kitty"]
auto_delete_empty = true           # daemon: auto-delete empty unfocused workspaces
hover_preview = true               # preview workspaces by hovering over cards
hide_empty_static = false          # hide empty workspaces from the row above the
                                   # keyboard (focused/urgent ones stay visible)
show_apps = true                   # a workspace without a name shows its app and
                                   # how many more windows it has ("firefox +2")
inhibit_compositor_shortcuts = true # suppress niri keybinds while the overlay is
                                   # open, so a still-held Mod+<key> reaches the
                                   # overlay instead of firing compositor binds
                                   # (binds with allow-inhibiting=false still fire)
confirm_delete = true              # delete mode: a workspace with windows needs a
                                   # second press of its key before they are closed
alt_variants = false               # Alt+key / Alt+click variants of switch and
                                   # move-window (see Usage)
layout = "qwerty"                  # arrangement of the drawn keys (see table
                                   # below); presses follow your XKB layout
theme = "gtk"                      # follows your GTK theme; or a built-in palette
                                   # ("dark", "nord", …) or a CSS file (see Theming)

[keybinds]
close = ["Escape", "Ctrl+c", "Ctrl+w", "Ctrl+q"]  # keys to dismiss the overlay
                                                  # (GTK key names; Caps Lock is
                                                  # ignored, "Ctrl+Shift+q" works)
# Modifiers: Ctrl/Control, Shift, Alt/Mod1, Super/Mod4/Mod. A letter or digit
# bound without Ctrl, Shift or Alt ("q", "Mod+q") takes that workspace key and
# produces a warning. When no bind is valid, the defaults apply.

[workspace.a]                          # key: a-z or 0-9
name = "Browser"                       # optional display name shown on the key
programs = ["firefox", "slack"]        # programs launched on create (replaces defaults)
# template = "dev"                     # or create it from a template, skipping
#                                      # the picker (see Templates); replaces programs
# Configured workspaces that don't exist yet appear as muted keys, one bound to
# a template under the template's title (its name while the title has variables).

[workspace.b]
programs = ["kitty --title myterm"]    # arguments split with shell quoting rules
# Quote arguments containing spaces: ["kitty --title 'my term'"]. No shell is
# involved — quoting only groups words.

[workspace.1]                          # digit workspaces work too
name = "Comms"
programs = ["slack", "discord"]

[workspace.q]
static = "01"                          # pin an existing niri workspace to this key
name = "Main"                          # optional display name shown on the key

[workspace.t]
scratchpad = "terminal"                # Umbriel only: toggle this scratchpad
```

#### Program windows

niri opens a window on whichever workspace is focused when it appears. If you
switch away while a new workspace's programs start, their windows are moved to
that workspace as they appear, without taking focus; each program is watched
for up to 15 seconds. When a new workspace starts two or more programs, their
columns are also put in list order once the windows appear, unless you have
switched to another workspace by then.

Each window is matched to its program by app id: through the executable name
(`firefox` for `org.mozilla.firefox`) or, for a wrapper, a later argument
(`flatpak run com.slack.Slack`, `uwsm app -- kitty`,
`sh -c 'sleep 1; exec foot'`). Only windows that open after the programs start
count, so a window of the same app that you open elsewhere before the
program's own can be taken for it. A window that matches no program keeps
niri's placement.

A program that has no window after those 15 seconds and whose command is not
installed is named in a desktop notification and on stderr. Nothing is reported
when only one of the two holds, or when some other window opened on the
workspace, which may be the program's own.

#### Static workspace mappings

If you have fixed named workspaces in your niri config (e.g. `workspace "01"`
bound to `Mod+Q`), `static = "<name>"` pins that workspace to the same key in
the overlay, mirroring your compositor keybinds. Pinned workspaces appear on
their key instead of in the row above the keyboard.

- Switch and move-window act on the existing workspace directly; nothing is created
- Delete mode is disabled for pinned keys (remove the workspace from your niri config instead)
- `programs` and `template` have no effect on a pinned key and produce a warning
- Empty pinned workspaces appear dimmed in switch mode (the key still works)
- Urgent windows highlight the key, like any other workspace card
- If the named workspace doesn't exist, the key appears disabled and pressing it shows an error
- Names match case-insensitively, as in niri
- A dynamic workspace name (`dyn-a`, `dyn-a Title`) can't be pinned and is
  ignored with a warning
- A name made of digits can be written as a number (`static = 1`); quote one
  with a leading zero (`static = "01"`)

#### Scratchpads

On Umbriel, `scratchpad = "<name>"` maps a key to a `[[scratchpad]]` from your
Umbriel config, like a `scratchpad-toggle <name>` keybind does. Switch mode
shows the scratchpad over the current workspace, launching its
`spawn_when_empty` command when it is empty, or hides it. Move-window mode puts
the focused window into it.

- The card shows `name`, or else the scratchpad's own name; it is outlined while the scratchpad is visible and dimmed while it is empty
- A scratchpad can't be deleted from here, and `programs` and `template` have no effect on its key and produce a warning
- A name Umbriel doesn't know, or any on niri, which has no scratchpads, leaves the key disabled

#### Templates

Templates let you choose from predefined program sets when creating a new workspace. When templates are defined and you press a key for a non-existing workspace, a picker appears instead of creating the workspace immediately.

```toml
[template.dev]
programs = ["kitty --directory {{project}}", "code {{project}}"]
key = "d"                        # optional hotkey shortcut
title = "{{task}}"               # optional workspace title (see below)
cwd = "{{project}}"              # optional local directory, see below
on_create = ['git -C "$NDW_VAR_PROJECT" switch "$NDW_VAR_BRANCH"']  # see Hooks

[template.dev.variables.project]
name = "Project"                 # display label shown in the input form
type = "dir"                     # dropdown from directory scan
dirs = ["~/dev", "~/work"]       # directories to scan for child dirs
depth = 1                        # scan depth (default 1)

[template.dev.variables.branch]
name = "Git branch"
type = "options"                 # dropdown from static list
options = ["main", "develop", "staging"]

[template.dev.variables.task]
name = "Task"
type = "text"                    # free-form input (default)

[template.ssh]                   # no title: the first variable names the workspace
programs = ["kitty ssh {{host}}"]

[template.ssh.variables.host]
name = "Host"
type = "command"                 # dropdown from shell command output,
command = "awk '/^Host [^*?]+$/ {print $2}' ~/.ssh/config"  # one option per line

[template.browser]
programs = ["firefox", "slack"]

[workspace.w]
template = "browser"             # key w always creates from browser
```

- Each template needs a `programs` list (templates with empty programs are skipped)
- The optional `key` field assigns a hotkey (a-z or 0-9) for quick selection in the picker; a digit can be written as a number (`key = 2`)
- Templates without a `key` get one auto-assigned (2-9 then a-z; `1` is reserved for the "Empty" option)
- The picker lists templates, and the input form lists variables, in the order they are declared; auto-assigned keys follow the same order. Home Manager writes the file in alphabetical order, so set `key` and `title` explicitly there
- The picker always includes an "Empty" option that uses `default_programs`
- Workspaces with per-key `[workspace.KEY].programs` skip the picker and create directly
- `[workspace.KEY].template = "NAME"` binds a template to a key, which then skips the picker: a template without variables creates at once, and one with variables opens its form, where Escape returns to the keyboard. The template replaces the key's `programs` (with a warning); an unknown template is ignored with a warning. The picker leaves the template out, since its key creates it; `switch KEY --template NAME` still takes it for any key
- Templates can define **variables** with `{{name}}` placeholders in program strings
- Placeholders are filled in after a program is split into arguments, so a value never breaks out of its argument: `"code {{path}}"` and `"kitty --title 'ws: {{path}}'"` both work with paths containing spaces
- `{{name|basename}}` inserts only the last component of a path (`/home/user/dev/myproject` → `myproject`). `basename` is the only filter; an unknown one produces a config warning
- A program that starts a shell (`sh -c '...'`) has that shell parse its script again, so a placeholder inside the script runs as shell code: a directory named `Bob's notes` breaks it, and a `command` option can run commands. Pass the value to the script as a positional parameter instead (a TOML `'''` string saves escaping the quotes):

  ```toml
  [template.nvim]
  programs = ['''sh -c 'cd "$1" && exec nvim' sh {{project}}''']

  [template.nvim.variables.project]
  name = "Project"
  ```
- Each variable has a required `name` (display label) and optional `type` (defaults to `"text"`)
- Variable types:
  - `"text"` — free-form text input (default); outputs whatever the user types
  - `"options"` — dropdown from a static list (`options` field); outputs the selected option string
  - `"command"` — dropdown from shell command output (`command` field); outputs the selected stdout line
  - `"dir"` — dropdown from directory scan (`dirs` field; hidden dirs excluded; symlinks to directories are included under their link path; `depth` controls scan depth, default 1); outputs the absolute path of the selected directory (e.g. `/home/user/dev/myproject`)
- If the source resolves to zero options, fails, or a `command` runs longer than 10 seconds, the variable falls back to free-form text input, where `dir` still requires an existing absolute directory; for a failure or timeout the form shows the reason (the first stderr line or the exit status). Leaving the form stops a `command` that is still running
- Enter takes the highlighted option. When the typed text matches nothing, `options` refuses and shows an error, `command` uses the typed text, and `dir` uses the typed path if it is an existing absolute directory (`~/` expanded)
- Templates with variables show an input form before creating the workspace
- Templates without variables create immediately as before
- The optional `title` field sets a display name on the workspace (shown on the key card):
  - Supports `{{var}}` substitution from template variables
  - If omitted and the template has variables, the first declared variable's value is used automatically
  - For `dir`-type variables, the automatic title is the basename (e.g. `/home/user/dev/myproject` → `myproject`), while an explicit `{{project}}` gives the full path; write `title = "dev: {{project|basename}}"` for `dev: myproject`
  - The full workspace name becomes `{prefix}{key} {title}` (e.g. `dyn-a myproject`)
- The optional `cwd` field records a local working directory for the workspace's
  processes, which `niri-dynamic-workspaces cwd` prints back later (see
  [Working directory](#working-directory)). It takes the same `{{var}}`
  placeholders as `programs`, and a leading `~/` is expanded. It is recorded
  when the workspace is created, so it survives the program exiting, a shell
  inside it changing directory, and switching away and back; it is forgotten
  when the workspace is deleted. [Hooks](#hooks) get it as `NDW_CWD`

#### Hooks

Shell commands that run automatically when workspaces are created or deleted:

```toml
[hooks]
on_create = ['notify-send "Created $NDW_WORKSPACE_NAME"']
on_delete = ["cleanup-workspace.sh"]
```

- `on_create` / `on_delete` are arrays of shell commands, each run with `sh -c`
- `on_create` runs whenever a workspace is created, also by `move-window`
- `on_delete` runs whenever a workspace is deleted, also when the daemon
  removes an empty one (`auto_delete_empty`); `NDW_TEMPLATE` is empty and no
  `NDW_VAR_*` are set for it, but `NDW_CWD` is
- Deleting a workspace asks its windows to close and runs `on_delete` once
  they have. If one is still open after 5 seconds (an editor asking to save,
  a terminal with a running job), the workspace keeps its name and `on_delete`
  does not run; after a delete from the overlay, a desktop notification says so
- niri launches them, like `programs`: they get niri's environment and
  working directory, keep running after the overlay closes, and are not part
  of the daemon's service
- An event's commands run one after another in the background; one that fails
  does not stop the next
- Their output is discarded; to debug a hook, redirect it
  (`my-hook >>/tmp/ndw-hooks.log 2>&1`)
- Variables are passed as environment variables — use shell double quotes (not single quotes) to expand them
- Environment variables set for each hook:
  - `NDW_WORKSPACE_NAME` — full workspace name, title included (e.g. `dyn-a My Project`)
  - `NDW_WORKSPACE_KEY` — single character key (e.g. `a`)
  - `NDW_CWD` — the directory recorded for the workspace by its template's
    `cwd`, whether or not it exists (empty when it has none). To stop a
    project's containers with its workspace:
    `on_delete = ['[ -n "$NDW_CWD" ] && cd "$NDW_CWD" && docker compose down']`
  - `NDW_TEMPLATE` — template name if used (empty otherwise)
  - `NDW_VAR_<NAME>` — template variable values. The name is uppercased and
    any character other than an ASCII letter or digit becomes `_` (`path` →
    `NDW_VAR_PATH`, `project-dir` → `NDW_VAR_PROJECT_DIR`); variables that
    map to the same name produce a config warning
- Templates can define additional `on_create` hooks that run after the global
  ones when the template creates a workspace:

```toml
[template.dev]
programs = ["kitty", "code {{path}}"]
on_create = ['git -C "$NDW_VAR_PATH" status']

[template.dev.variables.path]
name = "Project path"
```

#### Available keyboard layouts

| Layout   | Value      |
|----------|------------|
| QWERTY   | `qwerty`   |
| AZERTY   | `azerty`   |
| QWERTZ   | `qwertz`   |
| Dvorak   | `dvorak`   |
| Colemak  | `colemak`  |

All layouts contain the same 36 keys (a–z, 0–9) arranged in the physical positions of each keyboard layout. The value is case-insensitive.

`layout` only arranges the drawing. A key press selects the character the key
types. A key that types none of them (AZERTY's unshifted digits, a Cyrillic
letter) selects the one it carries at another level or in another group of your
keymap, so a non-Latin layout needs a Latin one next to it (niri
`layout "us,ru"`).

### Theming

![the built-in dark theme](docs/themes/dark.png)

Every theme is rendered in the [theme gallery](docs/themes.md).

`general.theme` picks the palette:

| Value | Result |
|-------|--------|
| `"gtk"` (default) | Follows your GTK theme, including libadwaita-style colours defined in `~/.config/gtk-4.0/gtk.css` (matugen, stylix, adw-gtk3, …). Themes without those names get them derived from GTK's core colours. |
| `"dark"`, `"light"` | Self-contained neutral palettes that ignore the GTK theme. |
| a palette name | `catppuccin-mocha`, `catppuccin-latte`, `gruvbox-dark`, `gruvbox-light`, `nord`, `dracula`, `tokyo-night`, `rose-pine`, `everforest`, `kanagawa`, `solarized-dark`, `solarized-light`, `flexoki-dark`, `flexoki-light`, `fireproof` — all shown in the [gallery](docs/themes.md). |
| a path | Your own CSS file. Anything containing `/` or ending in `.css` is a path; `~/` is expanded and relative paths start at the config file's directory. |

A theme file is ordinary [GTK CSS](https://docs.gtk.org/gtk4/css-properties.html) and only needs what it changes: primaries it leaves out still come from the GTK theme. It is re-read every time the overlay opens, daemon included; CSS errors are shown on a line under the overlay's hints and printed on stderr, and the rest of the file still applies.

```css
/* ~/.config/niri-dynamic-workspaces/mocha.css, with theme = "mocha.css" */
window {
    --bg: #1e1e2e;
    --fg: #cdd6f4;
    --accent: #89b4fa;
    --urgent: #f9e2af;
    --danger: #f38ba8;
}
```

[`themes/dark.css`](themes/dark.css) is a complete palette to copy from. To contribute one, add `themes/<name>.css` — every file there becomes a built-in name — and run `just render-themes`. A test fails when its secondary text has a contrast below 3:1.

#### Variables

All variables are set on `window`. The five primaries are enough for a full theme; the derived ones follow them unless you set them too.

| Primary | Used for |
|---------|----------|
| `--bg` | backdrop and base surface |
| `--fg` | text |
| `--accent` | focused workspace, selection |
| `--urgent` | urgent workspace |
| `--danger` | delete mode, errors |

| Derived | Default |
|---------|---------|
| `--backdrop-bg` | `--bg` at 85% opacity |
| `--card-bg` | `--bg` with 6% `--fg` mixed in |
| `--card-fg` | `--fg` |
| `--card-border`, `--card-border-hover` | `--card-fg` at 15% / 30% opacity |
| `--accent-fg` | `--bg` (text on `--accent`) |
| `--accent-text` | `--accent` (accent used as a text colour and outline) |
| `--urgent-fg` | `--bg` (text on `--urgent`) |

Under `theme = "gtk"`, `--card-bg`, `--card-fg`, `--accent-fg`, `--accent-text` and `--urgent-fg` come from the GTK theme instead.

Sizes scale with the monitor and are regenerated on every open, but a theme file wins over them: `--key-radius`, `--key-margin`, `--key-pad-v`, `--key-pad-h`, `--section-gap`, `--tab-radius`, `--tab-pad-h`, `--option-min-width`, and the font sizes `--font-char`, `--font-name`, `--font-detail`, `--font-tab`, `--font-footer`. The last three are never generated below 11 px, and `--font-name` falls back to `--font-detail` outside the cards when it is smaller.

```css
window { --key-radius: 0; --backdrop-bg: rgba(0, 0, 0, 0.6); }
```

#### Classes

For anything variables can't express, style the widgets directly.

| Selector | Widget |
|----------|--------|
| `window.mode-switch`, `.mode-delete`, `.mode-move-window` | the overlay, by current mode |
| `.backdrop` | full-screen background |
| `.content` | centred container of the current view |
| `.static-workspaces`, `.keyboard`, `.keyboard-row` | the row of static workspaces, the key grid and its rows |
| `.workspace-card` | a key or a static workspace; contains `.card-title`, then `.card-name` or, without a name, `.card-app` (see `show_apps`), and `.card-output` when the workspace is on another monitor |
| `.mode-tabs`, `.mode-tab` | mode bar; tabs carry `.switch`, `.delete` or `.move-window`, plus `.active` |
| `.hints`, `.hint`, `.error-message` | footer hints and the error line; the first hint carries `.confirm` while a delete waits for its second press |
| `.config-message` | the line under the hints naming config and theme problems; also carries `.error-message` |
| `.template-picker` | template view: `.template-title`, `.template-list`, `.template-option` (`.selected`) with `.template-key`, `.template-name`, `.template-programs` |
| `.variable-prompt` | variable view: `.variable-title`, `.variable-form`, `.variable-row`, `.variable-label`, `.variable-entry` (`.loading`) |
| `.fuzzy-list`, `.fuzzy-option` (`.selected`), `.fuzzy-more` | select-variable options; `.fuzzy-more` holds the hidden-match count or the no-match hint |

`.workspace-card` states: `.static` or `.dynamic`; `.uncreated`, `.empty` or `.occupied`; `.focused`; `.active` (focused, or the visible workspace of another output; by default `.focused` is filled with `--accent` and the other `.active` cards get an `--accent-text` outline); `.urgent`; `.disabled` (pressing it does nothing or fails in the current mode); `.confirm` (delete mode: waiting for the second press). By default `.uncreated` and `.disabled` cards, and empty pinned keys in switch mode, are dimmed.

```css
window.mode-delete .backdrop { background-color: rgba(60, 0, 0, 0.85); }
.workspace-card.uncreated { border-style: dashed; }
@media (prefers-color-scheme: light) { window { --accent: #1c71d8; } }  /* GTK 4.20+ */
```

Variable and class names are covered by semver. The widget tree between them is not, so prefer class selectors over child combinators.

### Usage

- **`niri-dynamic-workspaces`** or **`niri-dynamic-workspaces switch`** — opens the switcher overlay (press key to switch/create)
- **`niri-dynamic-workspaces delete`** — opens the delete overlay (press key to delete; a workspace with windows needs a second press, see `confirm_delete`)
- **`niri-dynamic-workspaces move-window`** — opens the move-window overlay (press a key to move the window that was focused when it opened)
- **`niri-dynamic-workspaces daemon`** — starts as a background daemon (no overlay shown)
- **`niri-dynamic-workspaces check`** — lists config problems and exits non-zero if there are any; needs no display. In a niri or Umbriel session it also notes programs that are not installed (see [Troubleshooting](#troubleshooting))
- **`niri-dynamic-workspaces rename <KEY|focused> [TITLE]`** — sets the title of an existing dynamic workspace, or clears it when TITLE is omitted or empty (see [Renaming](#renaming))
- **`niri-dynamic-workspaces list [--json]`** — prints the dynamic and pinned workspaces (see [Listing workspaces](#listing-workspaces))

Every command takes `-c/--config FILE` to read another config file.

Running the same command while its overlay is open closes the overlay, and
running another mode's command switches the open overlay to that mode. Keybinds
behave differently: with `inhibit_compositor_shortcuts` (on by default) the open
overlay receives niri's keybinds as plain keys, so pressing Mod+D again selects
workspace d. Press Escape to close the overlay.

With `alt_variants = true`, holding Alt while pressing a key or clicking a card
picks a variant: in Switch mode a workspace on another monitor is first pulled
onto the focused one (the footer shows this hint only with more than one
monitor), and in Move Window mode the window moves without focus following it.
Delete mode has no variant. It is off by default because with Alt as niri's
Mod, a Mod still held from opening the overlay would pick the variant too.

A card shows the workspace's title or configured name. One without either shows
the app of its active window, and its tooltip the full app id and the number of
windows; `show_apps = false` leaves it bare. With several monitors, a workspace
on another one than the overlay also shows that monitor's name, which leaves
one line instead of two for the name above it.

While open, the overlay tracks the compositor live: it follows the focused output across monitors and refreshes its cards when workspaces or windows change.

The overlay is a layer-shell surface with the namespace `niri-dynamic-workspaces`,
so niri layer rules can target it, for example to keep workspace titles out of
screen shares:

```kdl
layer-rule {
    match namespace="^niri-dynamic-workspaces$"
    block-out-from "screencast"
}
```

#### Direct mode (no overlay)

Pass a workspace key to act immediately without opening the overlay:

```bash
niri-dynamic-workspaces switch a        # switch to / create dyn-a
niri-dynamic-workspaces delete a        # close dyn-a's windows, then delete it
niri-dynamic-workspaces move-window a   # move focused window to dyn-a

niri-dynamic-workspaces switch a --here            # pull dyn-a onto the focused monitor
niri-dynamic-workspaces move-window a --no-follow  # send the window, stay where you are

# create dyn-p from a template "code" whose variables are project and branch
niri-dynamic-workspaces switch p --template code --var project=~/dev/app --var branch=main
niri-dynamic-workspaces switch t --title Notes   # create dyn-t titled "Notes"
niri-dynamic-workspaces switch p --ask --template code  # fill in project and branch in a form
```

Without `--ask` (below), a direct `switch` never opens the overlay.
`--template NAME` creates the workspace from a template, and every variable it
declares must be given with `--var NAME=VALUE`; a `dir` variable's value may
start with `~/`. The title comes from the template (see
[Templates](#templates)) unless `--title` sets one, also without a template;
`--title ""` leaves the workspace untitled. A key bound to a template
(`[workspace.KEY].template`) uses it without `--template`, so its variables
need `--var` too. The flags only apply when the workspace is created: when it
exists, `switch` focuses it and says so.

`switch KEY --ask` opens the overlay on what is missing instead of failing, so
one keybind can open a template's form. When the workspace exists it is focused
without asking. Otherwise the variable form opens for `--template NAME` or the
key's own template, with the `--var` values filled in, or the template picker
when the key has neither a template nor programs. With nothing left to ask, the
workspace is created at once. Escape closes the overlay, as there is no
keyboard behind it.

```kdl
binds {
    Mod+P hotkey-overlay-title="Project Workspace" { spawn "niri-dynamic-workspaces" "switch" "p" "--ask" "--template" "dev"; }
}
```

`--here` first moves an existing workspace from another monitor onto the
focused one, and niri keeps it there from then on. A new workspace is created
on the focused monitor anyway, and a pinned one stays where it is.
`--no-follow` moves the focused window and leaves focus on the current
workspace.

Errors and config warnings are printed in the invoking terminal, and a failed
action exits non-zero, also when a daemon handles the call. A relative
`--config` path is resolved against the caller's directory. A failed action
whose caller has no terminal, such as a keybind, also shows its error as a
desktop notification.

`delete` returns only after the windows have closed and the name is gone, so
`delete a && switch a` creates a fresh dyn-a. If a window is still open after
5 seconds, the workspace keeps its name and the command fails.

Without a daemon, a `switch` that creates a workspace with programs keeps
running until each program has a window, for up to 15 seconds, to place them
(see [Program windows](#program-windows)).

#### Working directory

`cwd` prints the local working directory recorded for a workspace: the focused
one, or the one whose key you pass. Nothing else goes to stdout and it changes
no focus, so a hotkey can use it:

```bash
niri-dynamic-workspaces cwd        # the focused workspace's directory
niri-dynamic-workspaces cwd a      # dyn-a's directory
```

A template records it with `cwd = "{{project}}"` (see
[Templates](#templates)); a key created without a template records none. It is
read back from the session's state directory (`$XDG_STATE_HOME`), so it does
not depend on the original terminal still running or on what a shell inside it
did to its own directory. Nothing is inferred from SSH commands or window
titles.

The command fails with no output when the workspace has no recorded directory,
when the directory no longer exists, and when the focused workspace is not a
dynamic one. A caller can then fall back:

```sh
# Open a terminal in the workspace's project directory, if it has one.
dir=$(niri-dynamic-workspaces cwd) && exec kitty --directory "$dir"
exec kitty
```

Deleting a workspace forgets its directory, and retitling keeps it, so a
recreated workspace never inherits the directory of the one it replaced.

#### Listing workspaces

`list` prints one line for each live dynamic workspace and each pinned one that
exists, in the order of the drawn keyboard: the key, a tab, and the name on its
card, or the compositor's name for a workspace without one. Like `cwd` it only
reads, and needs no display.

That is enough to search workspaces by title with fuzzel and switch to the
choice:

```kdl
binds {
    Mod+S hotkey-overlay-title="Search Workspaces" { spawn "sh" "-c" "key=$(niri-dynamic-workspaces list | fuzzel --dmenu | cut -f1) && [ -n \"$key\" ] && niri-dynamic-workspaces switch \"$key\""; }
}
```

`list --json` prints an array of objects for status bars and scripts:

| Field | Value |
|-------|-------|
| `key` | the workspace key |
| `name` | the full name, title included, like `dyn-a My project` |
| `title` | the name on the card: the configured one, else the title; `null` without either |
| `output` | the monitor it is on, or `null` |
| `focused` | whether it has the focus |
| `active` | whether it is the visible workspace of its monitor |
| `urgent` | whether it or one of its windows asks for attention |
| `windows` | the number of windows |
| `cwd` | the [working directory](#working-directory) recorded for it, or `null` |

Later versions may add fields but will not change or remove these. A key mapped
to a pinned workspace or a scratchpad does not list a dynamic workspace of the
same key, since pressing it goes elsewhere; scratchpads are not listed.

#### Renaming

`rename` changes a workspace's title after it was created and keeps its key:
`rename a "My project"` turns dyn-a into `dyn-a My project`, and
`rename focused` clears the focused workspace's title. It only renames dynamic
workspaces (rename a pinned one in niri's config), and fails when another
workspace already has the new name. A `[workspace.X].name` is shown on the
card in place of the title.

Bound with a prompt, it titles the workspace you are on:

```kdl
binds {
    Mod+Alt+R hotkey-overlay-title="Retitle Workspace" { spawn "sh" "-c" "t=$(fuzzel --dmenu --prompt-only 'Title: ') && niri-dynamic-workspaces rename focused -- \"$t\""; }
}
```

fuzzel exits non-zero when the prompt is cancelled, so the `&&` leaves the
title alone; submitting an empty prompt clears it. The `--` lets a title start
with `-`.

### Daemon mode

By default the overlay process starts fresh each time a keybind is pressed, which includes GTK and CSS initialization. For faster overlay display, start a background daemon at login:

```
spawn-at-startup "niri-dynamic-workspaces" "daemon"
```

The daemon keeps GTK initialized and subsequent `switch`/`delete`/`move-window` invocations are forwarded to it over D-Bus, skipping startup overhead.

With `auto_delete_empty`, the daemon also removes dynamic workspaces that are empty and unfocused, running the `on_delete` hooks for each. A workspace created with programs is left alone for its first 20 seconds, so switching away while they start does not remove it. The workspace the overlay was opened from is left alone until the overlay closes, so a hover preview can still return to it.

Config changes are picked up automatically: the daemon reloads the config file whenever its contents change, including on a Home Manager switch, so no restart is needed. If an edit breaks the file, auto-delete keeps following the last config that loaded, while the overlay opens with the defaults and names the problem.

After upgrading, restart the daemon: until then the old version keeps drawing the overlay and rejects options it does not know. The Home Manager module does this for you.

The Home Manager module enables daemon mode by default, as a user service that
starts with `graphical-session.target`. The service is skipped unless niri has
exported `NIRI_SOCKET` to the systemd user environment, as `niri --session`
does under niri-session or uwsm, or Umbriel its `UMBRIEL_SOCKET`, so other
desktop sessions don't start it. To disable it:

```nix
programs.niri-dynamic-workspaces.daemon = false;
```

### Troubleshooting

Config problems are shown on a line under the overlay's hints and printed in
the invoking terminal; a file that does not parse falls back to the defaults.
`niri-dynamic-workspaces check` lists every problem. With the Home Manager
module, the same problems fail the build (see `checkConfig`). The daemon logs to
stderr, which for the Home Manager service is
`journalctl --user -u niri-dynamic-workspaces`.

`check` also prints a note for each program in `default_programs`, a workspace
or a template whose command is neither on your `PATH` nor an existing
executable. A note does not change the exit status, and a command that is
itself a `{{variable}}` is skipped. It only looks when `NIRI_SOCKET` or
`UMBRIEL_SOCKET` is set: the Home Manager build runs `check` in a sandbox where
no program is installed.

A failure that would otherwise go unseen is also shown as a desktop
notification, if a notification daemon is running: a delete that fails after
the overlay has closed, a `switch`, `delete` or `move-window KEY` that fails
when run from a keybind, and a new workspace's program that is not installed
(see [Program windows](#program-windows)).

## Development

Common tasks are [just](https://just.systems) recipes (`just --list`). They
enter the Nix dev shell (`nix develop`) themselves unless one is active, so they
work from any shell with `just` installed; the dev shell provides it too. With
[direnv](https://direnv.net), `direnv allow` loads the dev shell on `cd`.

```bash
just build           # debug build; `just build --release` for an optimised one
just run switch      # run the binary with arguments
just fmt             # format the code
just lint            # clippy (all + pedantic), warnings as errors
just test            # unit tests, optionally filtered by name
just check           # fmt --check, lint, test and changelog-check, as CI gates
just flake-check     # build the Nix package, check the Home Manager module
```

### End-to-end tests

`e2e/` runs the overlay inside a nested headless niri and drives it with clicks,
key presses and screenshots, so the IPC choreography is exercised against a real
compositor:

```bash
just e2e                           # build, then run the whole suite
just e2e check_reports_problems    # only the named tests
just harness start                 # a session to drive by hand
```

See [e2e/README.md](e2e/README.md) for the harness verbs, how to drive a session
by hand, and how key presses are injected. `just render-themes` and
`just render-readme` regenerate the theme gallery and the README screenshot;
rerun them after changing `style.css`, `themes/` or the overlay's look.

### Changelog and releases

Every user-visible change adds an entry under `## [Unreleased]` in
[CHANGELOG.md](CHANGELOG.md), in the same commit, whether or not it lands through
a pull request. CI fails when the current version has no changelog section.

```bash
just release minor   # or patch, major, X.Y.Z
git push             # CI passes -> crates.io and a GitHub release
```

`release` moves the Unreleased entries into a dated section for the new version,
bumps `Cargo.toml` and `Cargo.lock`, and commits; it refuses when Unreleased is
empty or other files have changes, and it never pushes or tags. Once CI passes
on main, the release workflow publishes the crate and creates the GitHub release
with that section as its notes.

### Testing against a running daemon

An invocation is forwarded over D-Bus to whichever process owns the application
id, so a locally built overlay would otherwise be drawn by an installed daemon.
Debug builds (`cargo build`, `cargo run`) use
`dev.nickolaj.niri-dynamic-workspaces.Devel` instead.

To test a release build alongside an installed one, override the id:

```bash
NDW_APP_ID=dev.nickolaj.niri-dynamic-workspaces.Test ./target/release/niri-dynamic-workspaces
```
