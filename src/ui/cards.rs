use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, EventControllerMotion, GestureClick, Label, Orientation, Overlay,
};

use crate::backend;
use crate::config::ResolvedConfig;

use super::keys::{click_variant, KeyVariant};
use super::metrics::KeyboardMetrics;
use super::{
    dispatch_action, display_key_char, finish, focus_selected, focused_output_from, show_error,
    window_to_move, ActionContext, Mode, OverlaySession,
};

#[derive(Debug, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four bools represent independent workspace states"
)]
pub(super) struct StaticWorkspaceInfo {
    id: u64,
    /// Display label: the name, or the index of an unnamed workspace.
    name: String,
    is_focused: bool,
    is_active: bool,
    is_urgent: bool,
    is_empty: bool,
    /// As on [`DynWorkspaceInfo`], with the window count, for an unnamed
    /// workspace. A named card shows neither, so neither may rebuild the grid.
    app: Option<(String, usize)>,
}

#[derive(Debug, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "bools represent independent workspace states"
)]
pub(super) struct DynWorkspaceInfo {
    pub(super) char_id: char,
    pub(super) is_focused: bool,
    pub(super) is_active: bool,
    pub(super) is_uncreated: bool,
    pub(super) is_urgent: bool,
    /// Key is pinned to an existing (non-dynamic) workspace, or to a
    /// scratchpad, via config.
    pub(super) is_static: bool,
    /// Live workspace exists but holds no windows.
    pub(super) is_empty: bool,
    /// Windows on the live workspace.
    pub(super) window_count: usize,
    pub(super) name: Option<String>,
    /// App id that stands for an unnamed live workspace on its card: its
    /// active window's, else its first one's. Empty when no window has one,
    /// and `None` when the card shows no app.
    pub(super) app: Option<String>,
    pub(super) ws_name: Option<String>,
    /// Id of the live workspace; `None` when it does not exist.
    pub(super) ws_id: Option<u64>,
    pub(super) output: Option<String>,
}

impl DynWorkspaceInfo {
    fn uncreated(ch: char) -> Self {
        Self {
            char_id: ch,
            is_focused: false,
            is_active: false,
            is_uncreated: true,
            is_urgent: false,
            is_static: false,
            is_empty: false,
            window_count: 0,
            name: None,
            app: None,
            ws_name: None,
            ws_id: None,
            output: None,
        }
    }
}

/// Collect workspace IDs that contain at least one urgent window.
fn urgent_workspace_ids(windows: &[backend::Window]) -> HashSet<u64> {
    windows
        .iter()
        .filter(|w| w.is_urgent)
        .filter_map(|w| w.workspace_id)
        .collect()
}

/// Number of windows on each workspace that has any.
fn window_counts(windows: &[backend::Window]) -> HashMap<u64, usize> {
    let mut counts = HashMap::new();
    for id in windows.iter().filter_map(|w| w.workspace_id) {
        *counts.entry(id).or_insert(0) += 1;
    }
    counts
}

/// The app id that stands for `ws`, empty when no window on it has one;
/// `None` when it holds no windows or `show_apps` is off.
fn workspace_app(
    ws: &backend::Workspace,
    windows: &[backend::Window],
    config: &ResolvedConfig,
) -> Option<String> {
    if !config.show_apps {
        return None;
    }
    // By id: niri lists windows in no particular order, which would rebuild the grid.
    windows
        .iter()
        .filter(|w| w.workspace_id == Some(ws.id))
        .min_by_key(|w| (w.app_id.is_none(), Some(w.id) != ws.active_window_id, w.id))
        .map(|w| w.app_id.clone().unwrap_or_default())
}

fn build_dyn_workspace_infos(
    workspaces: &[backend::Workspace],
    windows: &[backend::Window],
    config: &ResolvedConfig,
) -> Vec<DynWorkspaceInfo> {
    let prefix = &config.workspace_prefix;
    let urgent_ws_ids = urgent_workspace_ids(windows);
    let counts = window_counts(windows);
    let count_on = |id| counts.get(&id).copied().unwrap_or(0);

    // Find the globally focused workspace
    let focused_ws_id = workspaces.iter().find(|ws| ws.is_focused).map(|ws| ws.id);

    let mut live_chars: HashSet<char> = HashSet::new();

    let mut infos: Vec<DynWorkspaceInfo> = workspaces
        .iter()
        .filter_map(|ws| {
            let ws_name = ws.name.as_ref()?;
            let (ch, title) = crate::config::parse_dynamic_name(ws_name, prefix)?;
            // Statically mapped keys always show their pinned workspace.
            if config.static_workspaces.contains_key(&ch) {
                return None;
            }

            live_chars.insert(ch);

            let is_focused = Some(ws.id) == focused_ws_id;
            let is_active = !is_focused && ws.is_active;

            let name = config.live_name(ch, title);
            let is_urgent = ws.is_urgent || urgent_ws_ids.contains(&ws.id);

            Some(DynWorkspaceInfo {
                char_id: ch,
                is_focused,
                is_active,
                is_uncreated: false,
                is_urgent,
                is_static: false,
                is_empty: count_on(ws.id) == 0,
                window_count: count_on(ws.id),
                app: name
                    .is_none()
                    .then(|| workspace_app(ws, windows, config))
                    .flatten(),
                name,
                ws_name: Some(ws_name.clone()),
                ws_id: Some(ws.id),
                output: ws.output.clone(),
            })
        })
        .collect();

    // Add uncreated configured workspaces
    let configured_chars: HashSet<char> = config
        .workspace_names
        .keys()
        .chain(config.workspace_programs.keys())
        .chain(config.workspace_templates.keys())
        .copied()
        .collect();

    for ch in configured_chars {
        if live_chars.contains(&ch) || config.static_workspaces.contains_key(&ch) {
            continue;
        }
        let mut info = DynWorkspaceInfo::uncreated(ch);
        info.name = config.uncreated_name(ch).map(str::to_owned);
        infos.push(info);
    }

    // Statically mapped keys mirror the state of their pinned workspace;
    // a missing target renders as uncreated (disabled).
    for (&ch, target) in &config.static_workspaces {
        let live = workspaces.iter().find(|ws| {
            ws.name
                .as_deref()
                .is_some_and(|n| backend::current().same_workspace_name(n, target))
        });
        let is_focused = live.is_some_and(|ws| Some(ws.id) == focused_ws_id);
        let name = config.live_name(ch, None);
        infos.push(DynWorkspaceInfo {
            char_id: ch,
            is_focused,
            is_active: !is_focused && live.is_some_and(|ws| ws.is_active),
            is_uncreated: live.is_none(),
            is_urgent: live.is_some_and(|ws| ws.is_urgent || urgent_ws_ids.contains(&ws.id)),
            is_static: true,
            is_empty: live.is_some_and(|ws| count_on(ws.id) == 0),
            window_count: live.map_or(0, |ws| count_on(ws.id)),
            app: live
                .filter(|_| name.is_none())
                .and_then(|ws| workspace_app(ws, windows, config)),
            name,
            ws_name: Some(target.clone()),
            ws_id: live.map(|ws| ws.id),
            output: live.and_then(|ws| ws.output.clone()),
        });
    }

    infos.sort_by_key(|i| i.char_id);
    infos
}

/// The keys pinned to a scratchpad; one the compositor lacks renders as
/// uncreated (disabled), and a visible one as active.
fn build_scratchpad_infos(
    scratchpads: &[backend::Scratchpad],
    config: &ResolvedConfig,
) -> Vec<DynWorkspaceInfo> {
    let info = |(&ch, name): (&char, &String)| {
        let live = scratchpads.iter().find(|pad| pad.name == *name);
        DynWorkspaceInfo {
            is_active: live.is_some_and(|pad| pad.is_visible),
            is_uncreated: live.is_none(),
            is_urgent: live.is_some_and(|pad| pad.is_urgent),
            is_static: true,
            is_empty: live.is_some_and(|pad| pad.window_count == 0),
            window_count: live.map_or(0, |pad| pad.window_count),
            name: Some(config.workspace_names.get(&ch).unwrap_or(name).clone()),
            ..DynWorkspaceInfo::uncreated(ch)
        }
    };
    config.scratchpads.iter().map(info).collect()
}

fn build_static_workspace_infos(
    workspaces: &[backend::Workspace],
    windows: &[backend::Window],
    config: &ResolvedConfig,
) -> Vec<StaticWorkspaceInfo> {
    let prefix = &config.workspace_prefix;

    let focused_output = workspaces
        .iter()
        .find(|ws| ws.is_focused)
        .and_then(|ws| ws.output.clone());

    let urgent_ws_ids = urgent_workspace_ids(windows);
    let counts = window_counts(windows);

    workspaces
        .iter()
        .filter(|ws| ws.output == focused_output)
        .filter(|ws| {
            ws.name
                .as_ref()
                .is_none_or(|n| crate::config::parse_dynamic_name(n, prefix).is_none())
        })
        // Workspaces pinned to a key appear on the keyboard, not in this row.
        .filter(|ws| {
            ws.name.as_ref().is_none_or(|n| {
                !config
                    .static_workspaces
                    .values()
                    .any(|t| backend::current().same_workspace_name(t, n))
            })
        })
        // Never hide the focused or urgent workspace, even when empty.
        .filter(|ws| {
            !config.hide_empty_static
                || counts.contains_key(&ws.id)
                || ws.is_focused
                || ws.is_urgent
                || urgent_ws_ids.contains(&ws.id)
        })
        .map(|ws| StaticWorkspaceInfo {
            id: ws.id,
            name: ws.name.clone().unwrap_or_else(|| ws.idx.to_string()),
            is_focused: ws.is_focused,
            is_active: !ws.is_focused && ws.is_active,
            is_urgent: ws.is_urgent || urgent_ws_ids.contains(&ws.id),
            is_empty: !counts.contains_key(&ws.id),
            app: ws
                .name
                .is_none()
                .then(|| workspace_app(ws, windows, config))
                .flatten()
                .map(|app| (app, counts.get(&ws.id).copied().unwrap_or(0))),
        })
        .collect()
}

// --- Keyboard layout builders ---

/// Build a map of all keyboard keys to their workspace info.
/// Keys without a live or configured workspace get a default empty entry.
fn build_full_keyboard_info(
    workspaces: &[backend::Workspace],
    windows: &[backend::Window],
    scratchpads: &[backend::Scratchpad],
    config: &ResolvedConfig,
) -> HashMap<char, DynWorkspaceInfo> {
    // A key's scratchpad comes last, so it wins over a live dynamic workspace.
    let mut map: HashMap<char, DynWorkspaceInfo> =
        build_dyn_workspace_infos(workspaces, windows, config)
            .into_iter()
            .chain(build_scratchpad_infos(scratchpads, config))
            .map(|info| (info.char_id, info))
            .collect();

    for row in config.layout.rows {
        for &ch in *row {
            map.entry(ch)
                .or_insert_with(|| DynWorkspaceInfo::uncreated(ch));
        }
    }

    map
}

/// Everything the grid view renders from niri's state, compared to skip
/// refreshes that change no card. Window titles are not part of it: only app
/// ids are, and only those a card shows.
#[derive(Debug, PartialEq)]
pub(super) struct GridModel {
    pub(super) keyboard: Rc<HashMap<char, DynWorkspaceInfo>>,
    pub(super) static_row: Vec<StaticWorkspaceInfo>,
    /// Output the grid shows, for hover-preview gating.
    pub(super) focused_output: Option<String>,
    /// Whether the workspaces span more than one output.
    pub(super) multi_output: bool,
    /// Why the scratchpads could not be listed, which disables their keys only.
    pub(super) scratchpad_error: Option<String>,
}

impl GridModel {
    pub(super) fn new(
        workspaces: &[backend::Workspace],
        windows: &[backend::Window],
        scratchpads: anyhow::Result<Vec<backend::Scratchpad>>,
        config: &ResolvedConfig,
    ) -> Self {
        let mut outputs = workspaces.iter().map(|ws| &ws.output);
        let (scratchpads, scratchpad_error) = match scratchpads {
            Ok(scratchpads) => (scratchpads, None),
            Err(e) => (Vec::new(), Some(format!("{e:#}"))),
        };
        Self {
            keyboard: Rc::new(build_full_keyboard_info(
                workspaces,
                windows,
                &scratchpads,
                config,
            )),
            static_row: build_static_workspace_infos(workspaces, windows, config),
            focused_output: focused_output_from(workspaces),
            multi_output: outputs
                .next()
                .is_some_and(|first| outputs.any(|o| o != first)),
            scratchpad_error,
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "bools represent independent workspace states"
)]
struct CardState {
    is_static: bool,
    is_focused: bool,
    is_active: bool,
    is_urgent: bool,
    is_uncreated: bool,
    is_empty: bool,
    is_disabled: bool,
    /// Delete mode is waiting for a second press on this card.
    is_confirm: bool,
}

/// CSS classes for a workspace card; documented in README "Theming", so renaming one is breaking.
fn card_classes(state: &CardState) -> Vec<&'static str> {
    let mut classes = vec![
        "workspace-card",
        if state.is_static { "static" } else { "dynamic" },
    ];
    if state.is_focused {
        classes.push("focused");
    }
    if state.is_focused || state.is_active {
        classes.push("active");
    }
    if state.is_urgent {
        classes.push("urgent");
    }
    if state.is_uncreated {
        classes.push("uncreated");
    } else if state.is_empty {
        classes.push("empty");
    } else {
        classes.push("occupied");
    }
    if state.is_disabled {
        classes.push("disabled");
    }
    if state.is_confirm {
        classes.push("confirm");
    }
    classes
}

/// Create the outer card box (with CSS classes and fixed size) and an inner centering box.
fn build_card_shell(classes: Vec<&str>, key_size: i32) -> (GtkBox, GtkBox) {
    let card = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(0)
        .css_classes(classes)
        .halign(Align::Center)
        .valign(Align::Center)
        .build();
    card.set_size_request(key_size, key_size);

    let inner = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(0)
        .valign(Align::Center)
        .halign(Align::Center)
        .build();
    // An overlay does not measure what it shows, so long text cannot widen the
    // card and push its row out of line.
    let frame = Overlay::builder().vexpand(true).build();
    frame.add_overlay(&inner);
    card.append(&frame);

    (card, inner)
}

/// Characters per line of a card's name. `--font-name` is 13% of the key and
/// `--key-pad-h` 10%, so about 11 fit at any key size; 10 leaves a margin.
const CARD_NAME_MAX_CHARS: i32 = 10;

/// The short form of an app id: the last part of a reverse-DNS one
/// (`org.gnome.Nautilus`), and any other id as it is.
fn short_app_id(app_id: &str) -> &str {
    let parts: Vec<&str> = app_id.split('.').collect();
    let is_reverse_dns = parts.len() > 2
        && parts.iter().all(|part| !part.is_empty())
        && parts[0].chars().all(|c| c.is_ascii_lowercase());
    match parts.as_slice() {
        // `org.telegram.desktop`, `org.gnome.Nautilus.Devel`
        [.., app, "desktop" | "Devel"] if is_reverse_dns => app,
        [.., app] if is_reverse_dns => app,
        _ => app_id,
    }
}

pub(super) fn window_count_text(count: usize) -> String {
    let windows = if count == 1 { "window" } else { "windows" };
    format!("{count} {windows}")
}

/// What an unnamed card shows for its windows: `firefox +2`, or only their
/// number when none has an app id.
fn app_text(app_id: &str, window_count: usize) -> String {
    match (short_app_id(app_id), window_count) {
        ("", count) => window_count_text(count),
        (app, 0 | 1) => app.to_owned(),
        (app, count) => format!("{app} +{}", count - 1),
    }
}

/// The output a card names: its workspace's, when that is not the one shown.
fn other_output<'a>(info: &'a DynWorkspaceInfo, shown: Option<&str>) -> Option<&'a str> {
    let output = info.output.as_deref()?;
    (shown? != output).then_some(output)
}

/// A card's line under its title, of at most `lines` lines.
fn card_label(text: &str, class: &str, lines: i32) -> Label {
    Label::builder()
        .label(text)
        .css_classes([class])
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .lines(lines)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .max_width_chars(CARD_NAME_MAX_CHARS)
        .justify(gtk4::Justification::Center)
        .build()
}

/// Name the app on a card without a name, with the full id in the card's tooltip.
fn add_app(card: &GtkBox, inner: &GtkBox, app_id: &str, window_count: usize, lines: i32) {
    let label = card_label(&app_text(app_id, window_count), "card-app", lines);
    // Keeps the window count at the end of a long one.
    label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    inner.append(&label);
    let count = window_count_text(window_count);
    card.set_tooltip_text(Some(&match app_id {
        "" => count,
        _ => format!("{app_id}\n{count}"),
    }));
}

/// Show the label's full text as a tooltip while it is ellipsized.
fn tooltip_when_ellipsized(label: &Label) {
    label.set_has_tooltip(true);
    label.connect_query_tooltip(|label, _, _, _, tooltip| {
        let clipped = label.layout().is_ellipsized();
        if clipped {
            tooltip.set_text(Some(&label.text()));
        }
        clipped
    });
}

/// Attach a hover-preview controller that focuses a workspace on mouse enter.
///
/// The session's `hover_armed` flag prevents hover-preview from firing when
/// the cursor is already over a card the moment the overlay appears. It is
/// set to `true` by the window-level motion controller after the first real
/// mouse movement.
fn attach_hover_preview(widget: &GtkBox, ws_id: u64, session: &Rc<OverlaySession>) {
    let hover_session = session.clone();
    let motion = EventControllerMotion::new();
    motion.connect_enter(move |_, _, _| {
        if hover_session.hover_armed.get()
            && hover_session.preview.should_focus(ws_id)
            && backend::current().focus_workspace_by_id(ws_id).is_ok()
        {
            hover_session.preview.focused(ws_id);
        }
    });
    widget.add_controller(motion);
}

/// Whether pressing the key in `mode` does nothing or fails, which `.disabled`
/// promises themes. Uncreated keys are valid targets: pressing one creates it.
fn key_disabled(info: &DynWorkspaceInfo, mode: Mode) -> bool {
    let missing_target = info.is_static && info.is_uncreated;
    match mode {
        Mode::Normal => missing_target,
        // The window being moved is already on the focused workspace.
        Mode::MoveWindow => info.is_focused || missing_target,
        Mode::Delete => info.is_uncreated || info.is_static,
    }
}

fn build_key_widget(
    info: &DynWorkspaceInfo,
    mode: Mode,
    ctx: &ActionContext,
    metrics: &KeyboardMetrics,
) -> GtkBox {
    let is_disabled = key_disabled(info, mode);
    let classes = card_classes(&CardState {
        is_static: info.is_static,
        is_focused: info.is_focused,
        is_active: info.is_active,
        is_urgent: info.is_urgent,
        is_uncreated: info.is_uncreated,
        is_empty: info.is_empty,
        is_disabled,
        is_confirm: mode == Mode::Delete && ctx.session.delete_armed.get() == Some(info.char_id),
    });

    let (key_box, inner) = build_card_shell(classes, metrics.key_size);

    let char_label = Label::builder()
        .label(display_key_char(info.char_id))
        .css_classes(["card-title"])
        .build();
    inner.append(&char_label);

    // A card has room for two lines under its title.
    let output = other_output(info, ctx.focused_output.as_deref());
    let lines = if output.is_some() { 1 } else { 2 };
    if let Some(ref name) = info.name {
        let name_label = card_label(name, "card-name", lines);
        tooltip_when_ellipsized(&name_label);
        inner.append(&name_label);
    } else if let Some(ref app) = info.app {
        add_app(&key_box, &inner, app, info.window_count, lines);
    }
    if let Some(output) = output {
        let output_label = card_label(output, "card-output", 1);
        tooltip_when_ellipsized(&output_label);
        inner.append(&output_label);
    }

    // Click handler
    let ch = info.char_id;
    let click_ctx = ctx.clone();
    let click = GestureClick::new();
    click.connect_released(move |gesture, _, _, _| {
        let variant = click_variant(gesture.current_event_state(), click_ctx.alt_variants());
        dispatch_action(ch, &click_ctx, variant);
    });
    key_box.add_controller(click);

    // Hover preview: focus workspace on mouse enter (Normal mode, created cards only).
    // Only enable for workspaces on the same output to avoid jumping the cursor.
    if !is_disabled && mode == Mode::Normal && ctx.session.config.hover_preview {
        let same_output = match (&info.output, &ctx.focused_output) {
            (Some(ws_out), Some(focus_out)) => ws_out == focus_out,
            _ => false,
        };
        if same_output {
            if let Some(ws_id) = info.ws_id {
                attach_hover_preview(&key_box, ws_id, &ctx.session);
            }
        }
    }

    key_box
}

pub(super) fn build_keyboard(
    infos: &HashMap<char, DynWorkspaceInfo>,
    mode: Mode,
    ctx: &ActionContext,
    metrics: &KeyboardMetrics,
) -> GtkBox {
    let keyboard = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(metrics.key_gap)
        .css_classes(["keyboard"])
        .halign(Align::Center)
        .build();

    for (row_idx, row) in metrics.layout.rows.iter().enumerate() {
        let row_box = GtkBox::builder()
            .orientation(Orientation::Horizontal)
            .spacing(metrics.key_gap)
            .css_classes(["keyboard-row"])
            .margin_start(metrics.row_margin(row_idx))
            .build();

        for &ch in *row {
            if let Some(info) = infos.get(&ch) {
                row_box.append(&build_key_widget(info, mode, ctx, metrics));
            }
        }

        keyboard.append(&row_box);
    }

    keyboard
}

fn build_static_card(
    info: &StaticWorkspaceInfo,
    mode: Mode,
    ctx: &ActionContext,
    metrics: &KeyboardMetrics,
) -> GtkBox {
    let is_disabled = match mode {
        Mode::Delete => true,
        Mode::MoveWindow => info.is_empty || info.is_focused,
        Mode::Normal => info.is_empty,
    };
    let classes = card_classes(&CardState {
        is_static: true,
        is_focused: info.is_focused,
        is_active: info.is_active,
        is_urgent: info.is_urgent,
        is_uncreated: false,
        is_empty: info.is_empty,
        is_disabled,
        is_confirm: false,
    });

    let (card, inner) = build_card_shell(classes, metrics.key_size);

    let name_label = Label::builder()
        .label(&info.name)
        .css_classes(["card-title"])
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .max_width_chars(6)
        .build();
    tooltip_when_ellipsized(&name_label);
    inner.append(&name_label);
    if let Some((ref app, window_count)) = info.app {
        add_app(&card, &inner, app, window_count, 2);
    }

    if !is_disabled {
        let id = info.id;
        let click_ctx = ctx.clone();
        let click = GestureClick::new();
        click.connect_released(move |gesture, _, _, _| {
            // Only Move Window has a variant here: the row holds this output's workspaces alone.
            let follow = click_variant(gesture.current_event_state(), click_ctx.alt_variants())
                == KeyVariant::Plain;
            let result = match click_ctx.mode {
                Mode::Normal => focus_selected(&click_ctx, id),
                Mode::MoveWindow => window_to_move(&click_ctx).and_then(|window| {
                    backend::current().move_window_to_workspace_by_id(id, Some(window), follow)
                }),
                Mode::Delete => return,
            };
            if let Err(e) = result {
                show_error(&click_ctx, &format!("Failed: {e:#}"));
                return;
            }
            finish(&click_ctx);
        });
        card.add_controller(click);

        if mode == Mode::Normal && ctx.session.config.hover_preview {
            attach_hover_preview(&card, info.id, &ctx.session);
        }
    }

    card
}

pub(super) fn build_static_workspace_row(
    infos: &[StaticWorkspaceInfo],
    mode: Mode,
    ctx: &ActionContext,
    metrics: &KeyboardMetrics,
) -> GtkBox {
    let row = GtkBox::builder()
        .orientation(Orientation::Horizontal)
        .spacing(metrics.key_gap)
        .css_classes(["static-workspaces"])
        .halign(Align::Center)
        .build();

    for info in infos {
        row.append(&build_static_card(info, mode, ctx, metrics));
    }

    row
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backend::test_helpers::{test_window, test_workspace};
    use crate::config::ALL_LAYOUTS;

    // --- Keyboard layout coverage ---

    #[test]
    fn all_layouts_have_36_keys() {
        for layout in ALL_LAYOUTS {
            let total: usize = layout.rows.iter().map(|r| r.len()).sum();
            assert_eq!(total, 36, "{} has {total} keys", layout.name);
        }
    }

    #[test]
    fn all_layout_keys_are_valid_workspace_chars() {
        for layout in ALL_LAYOUTS {
            for row in layout.rows {
                for &ch in *row {
                    assert!(
                        crate::config::is_workspace_char(ch),
                        "{}: '{ch}' should be a valid workspace char",
                        layout.name
                    );
                }
            }
        }
    }

    #[test]
    fn all_workspace_chars_present_in_all_layouts() {
        for layout in ALL_LAYOUTS {
            let chars: HashSet<char> = layout.rows.iter().flat_map(|r| r.iter().copied()).collect();
            for ch in 'a'..='z' {
                assert!(
                    chars.contains(&ch),
                    "{}: missing letter '{ch}'",
                    layout.name
                );
            }
            for ch in '0'..='9' {
                assert!(chars.contains(&ch), "{}: missing digit '{ch}'", layout.name);
            }
        }
    }

    #[test]
    fn all_layouts_no_duplicate_keys() {
        for layout in ALL_LAYOUTS {
            let all_chars: Vec<char> = layout.rows.iter().flat_map(|r| r.iter().copied()).collect();
            let unique: HashSet<char> = all_chars.iter().copied().collect();
            assert_eq!(
                all_chars.len(),
                unique.len(),
                "{}: has duplicate keys",
                layout.name
            );
        }
    }

    #[test]
    fn all_layouts_row_offsets_match_rows() {
        for layout in ALL_LAYOUTS {
            assert_eq!(
                layout.row_offsets.len(),
                layout.rows.len(),
                "{}: row_offsets length mismatch",
                layout.name
            );
        }
    }

    // --- build_dyn_workspace_infos helpers & tests ---

    pub(in crate::ui) fn default_test_config() -> ResolvedConfig {
        crate::config::resolve_toml("").0
    }

    /// A template without a hotkey, title or variables.
    pub(in crate::ui) fn test_template(name: &str) -> crate::config::Template {
        crate::config::Template {
            name: name.to_string(),
            programs: vec!["kitty".to_string()],
            key: None,
            variables: Vec::new(),
            on_create: Vec::new(),
            title: None,
            cwd: None,
        }
    }

    #[test]
    fn build_dyn_workspace_infos_basic() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-b"), false),
            test_workspace(20, Some("dyn-a"), true),
        ];
        let windows = vec![
            test_window(1, 20, "firefox"),
            test_window(2, 20, "kitty"),
            test_window(3, 10, "slack"),
        ];
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 2);
        // Sorted by char_id
        assert_eq!(infos[0].char_id, 'a');
        assert_eq!(infos[0].ws_id, Some(20));
        assert_eq!(infos[1].char_id, 'b');
        assert_eq!(infos[1].ws_id, Some(10));
    }

    #[test]
    fn build_dyn_workspace_infos_counts_windows() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-a"), true),
            test_workspace(20, Some("dyn-b"), false),
        ];
        let windows = vec![test_window(1, 10, "firefox"), test_window(2, 10, "kitty")];

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &default_test_config());

        assert_eq!(infos[0].window_count, 2);
        assert!(!infos[0].is_empty);
        assert_eq!(infos[1].window_count, 0);
        assert!(infos[1].is_empty);
    }

    #[test]
    fn build_dyn_workspace_infos_titled_workspace() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-a My Project"), true),
            test_workspace(20, Some("dyn-b"), false),
        ];
        let windows = vec![];
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].char_id, 'a');
        assert_eq!(infos[0].name.as_deref(), Some("My Project"));
        assert_eq!(infos[0].ws_name.as_deref(), Some("dyn-a My Project"));
        // 'b' has no title, no configured name
        assert_eq!(infos[1].char_id, 'b');
        assert!(infos[1].name.is_none());
    }

    #[test]
    fn build_dyn_workspace_infos_configured_name_overrides_title() {
        let workspaces = vec![test_workspace(10, Some("dyn-a Some Title"), true)];
        let windows = vec![];
        let mut config = default_test_config();
        config.workspace_names.insert('a', "Configured".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 1);
        // Configured name takes precedence over title from ws_name
        assert_eq!(infos[0].name.as_deref(), Some("Configured"));
    }

    #[test]
    fn build_dyn_workspace_infos_uncreated() {
        let workspaces = vec![test_workspace(10, Some("dyn-a"), true)];
        let windows = vec![];
        let mut config = default_test_config();
        config.workspace_names.insert('b', "Browser".to_string());
        config
            .workspace_programs
            .insert('b', vec!["firefox".to_string()]);

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 2);
        // 'a' is live, 'b' is uncreated
        assert!(!infos[0].is_uncreated);
        assert_eq!(infos[0].char_id, 'a');
        assert!(infos[1].is_uncreated);
        assert_eq!(infos[1].char_id, 'b');
        assert_eq!(infos[1].name.as_deref(), Some("Browser"));
    }

    #[test]
    fn build_dyn_workspace_infos_uncreated_template_key() {
        let mut config = default_test_config();
        config.templates = vec![test_template("notes")];
        config.workspace_templates.insert('n', "notes".to_string());

        let infos = build_dyn_workspace_infos(&[], &[], &config);
        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_uncreated);
        assert_eq!(infos[0].name.as_deref(), Some("notes"));

        // Once it exists, the key shows the live workspace only.
        let live = [test_workspace(10, Some("dyn-n Title"), true)];
        let infos = build_dyn_workspace_infos(&live, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name.as_deref(), Some("Title"));
    }

    #[test]
    fn build_dyn_workspace_infos_ignores_non_prefix() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-a"), true),
            test_workspace(20, Some("other-b"), false),
            test_workspace(30, None, false),
        ];
        let windows = vec![];
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].char_id, 'a');
    }

    #[test]
    fn build_dyn_workspace_infos_urgency() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-a"), true),
            test_workspace(20, Some("dyn-b"), false),
        ];
        let mut urgent_window = test_window(1, 20, "slack");
        urgent_window.is_urgent = true;
        let windows = vec![test_window(2, 10, "firefox"), urgent_window];
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 2);
        assert!(!infos[0].is_urgent); // 'a' — no urgent windows
        assert!(infos[1].is_urgent); // 'b' — has an urgent window
    }

    #[test]
    fn build_dyn_workspace_infos_focused_and_active() {
        let mut ws_active = test_workspace(20, Some("dyn-b"), false);
        ws_active.is_active = true;
        let workspaces = vec![
            test_workspace(10, Some("dyn-a"), true),  // focused
            ws_active,                                // active but not focused
            test_workspace(30, Some("dyn-c"), false), // neither
        ];
        let windows = vec![];
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert_eq!(infos.len(), 3);
        // 'a' — focused
        assert!(infos[0].is_focused);
        assert!(!infos[0].is_active);
        // 'b' — active (not focused)
        assert!(!infos[1].is_focused);
        assert!(infos[1].is_active);
        // 'c' — neither
        assert!(!infos[2].is_focused);
        assert!(!infos[2].is_active);
    }

    // --- app names ---

    #[test]
    fn short_app_id_keeps_the_telling_part() {
        for (id, short) in [
            ("firefox", "firefox"),
            ("org.gnome.Nautilus", "Nautilus"),
            ("com.mitchellh.ghostty", "ghostty"),
            ("com.github.wwmm.easyeffects", "easyeffects"),
            ("org.telegram.desktop", "telegram"),
            ("org.gnome.Nautilus.Devel", "Nautilus"),
            ("steam_app_1234", "steam_app_1234"),
            // Dots that separate no domain.
            ("gimp-2.10", "gimp-2.10"),
            ("Minecraft 1.20.1", "Minecraft 1.20.1"),
            (
                "chrome-app.slack.com__-Default",
                "chrome-app.slack.com__-Default",
            ),
            ("main.py", "main.py"),
            ("org.gnome.", "org.gnome."),
            ("..", ".."),
            ("", ""),
        ] {
            assert_eq!(short_app_id(id), short, "{id}");
        }
    }

    #[test]
    fn app_text_counts_the_other_windows() {
        assert_eq!(app_text("firefox", 1), "firefox");
        assert_eq!(app_text("org.gnome.Nautilus", 3), "Nautilus +2");
        assert_eq!(app_text("", 1), "1 window");
        assert_eq!(app_text("", 2), "2 windows");
    }

    /// The app on the card of workspace 10, whose active window is `active`.
    fn app_of(active: Option<u64>, windows: &[backend::Window]) -> Option<String> {
        let mut ws = test_workspace(10, Some("dyn-a"), true);
        ws.active_window_id = active;
        let infos = build_dyn_workspace_infos(&[ws], windows, &default_test_config());
        infos[0].app.clone()
    }

    #[test]
    fn unnamed_card_shows_the_active_app_else_the_first() {
        let windows = [
            test_window(3, 10, "slack"),
            test_window(2, 10, "kitty"),
            test_window(1, 20, "firefox"),
        ];
        assert_eq!(app_of(Some(3), &windows).as_deref(), Some("slack"));
        assert_eq!(app_of(None, &windows).as_deref(), Some("kitty"));
        assert_eq!(app_of(Some(9), &windows).as_deref(), Some("kitty"));
        assert_eq!(app_of(None, &[]), None);
    }

    #[test]
    fn unnamed_card_skips_windows_without_an_app_id() {
        let windows = [test_window(1, 10, ""), test_window(2, 10, "kitty")];
        assert_eq!(app_of(Some(1), &windows).as_deref(), Some("kitty"));
        assert_eq!(app_of(Some(1), &windows[..1]).as_deref(), Some(""));
    }

    #[test]
    fn named_cards_and_show_apps_off_show_no_app() {
        let workspaces = [
            test_workspace(10, Some("dyn-a Title"), true),
            test_workspace(20, Some("dyn-b"), false),
            test_workspace(30, Some("dyn-c"), false),
            test_workspace(40, Some("01"), false),
        ];
        let windows = [10, 20, 30, 40].map(|ws| test_window(ws, ws, "kitty"));
        let mut config = default_test_config();
        config.workspace_names.insert('b', "Named".to_string());
        config.static_workspaces.insert('q', "01".to_string());
        let shown = |config: &ResolvedConfig| -> String {
            let infos = build_dyn_workspace_infos(&workspaces, &windows, config);
            let with_app = infos.iter().filter(|info| info.app.is_some());
            with_app.map(|info| info.char_id).collect()
        };
        assert_eq!(shown(&config), "cq");
        config.workspace_names.insert('q', "Main".to_string());
        assert_eq!(shown(&config), "c");
        config.show_apps = false;
        assert_eq!(shown(&config), "");
    }

    #[test]
    fn static_row_shows_the_app_of_unnamed_workspaces() {
        let workspaces = [
            test_workspace(1, None, true),
            test_workspace(2, Some("mail"), false),
        ];
        let windows = [test_window(1, 1, "kitty"), test_window(2, 2, "kitty")];
        let infos = build_static_workspace_infos(&workspaces, &windows, &default_test_config());
        assert_eq!(infos[0].app, Some(("kitty".to_string(), 1)));
        assert_eq!(infos[1].app, None);
    }

    #[test]
    fn other_output_only_names_one_not_shown() {
        let on = |output: Option<&str>| DynWorkspaceInfo {
            output: output.map(String::from),
            ..live_key('a')
        };
        assert_eq!(other_output(&on(Some("DP-2")), Some("DP-1")), Some("DP-2"));
        assert_eq!(other_output(&on(Some("DP-1")), Some("DP-1")), None);
        assert_eq!(other_output(&on(Some("DP-1")), None), None);
        assert_eq!(other_output(&on(None), Some("DP-1")), None);
    }

    // --- static workspace mappings ---

    #[test]
    fn build_dyn_workspace_infos_static_mapping_live() {
        let mut ws = test_workspace(5, Some("01"), true);
        ws.is_active = true;
        let workspaces = vec![ws];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &[], &config);

        assert_eq!(infos.len(), 1);
        let info = &infos[0];
        assert_eq!(info.char_id, 'q');
        assert!(info.is_static);
        assert!(!info.is_uncreated);
        assert!(info.is_focused);
        assert!(!info.is_active); // focused trumps active
        assert_eq!(info.ws_name.as_deref(), Some("01"));
        assert_eq!(info.ws_id, Some(5));
        // No configured display name → no name label
        assert_eq!(info.name, None);
        assert_eq!(info.output.as_deref(), Some("DP-1"));
        // No windows → empty
        assert!(info.is_empty);
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_occupied_not_empty() {
        let workspaces = vec![test_workspace(5, Some("01"), false)];
        let windows = vec![test_window(1, 5, "firefox")];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &windows, &config);

        assert!(!infos[0].is_empty);
        assert_eq!(infos[0].window_count, 1);
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_workspace_urgency_flag() {
        let mut ws = test_workspace(5, Some("01"), false);
        ws.is_urgent = true;
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        // Urgency from the workspace flag alone, without any urgent window
        let infos = build_dyn_workspace_infos(&[ws], &[], &config);

        assert!(infos[0].is_urgent);
    }

    #[test]
    fn build_dyn_workspace_infos_workspace_urgency_flag() {
        let mut ws = test_workspace(10, Some("dyn-a"), false);
        ws.is_urgent = true;
        let config = default_test_config();

        let infos = build_dyn_workspace_infos(&[ws], &[], &config);

        assert!(infos[0].is_urgent);
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_missing_target() {
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());
        config.workspace_names.insert('q', "Main".to_string());

        let infos = build_dyn_workspace_infos(&[], &[], &config);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_static);
        assert!(infos[0].is_uncreated);
        assert_eq!(infos[0].ws_id, None);
        // Configured display name overrides the target workspace name
        assert_eq!(infos[0].name.as_deref(), Some("Main"));
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_ignores_case() {
        let workspaces = vec![test_workspace(5, Some("Mail"), false)];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "mail".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &[], &config);

        assert!(!infos[0].is_uncreated);
        assert_eq!(infos[0].ws_id, Some(5));
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_wins_over_dyn() {
        let workspaces = vec![
            test_workspace(1, Some("dyn-q"), false),
            test_workspace(2, Some("01"), true),
        ];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &[], &config);

        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_static);
        assert_eq!(infos[0].ws_name.as_deref(), Some("01"));
    }

    #[test]
    fn build_dyn_workspace_infos_static_mapping_urgency() {
        let workspaces = vec![test_workspace(5, Some("01"), false)];
        let mut win = test_window(1, 5, "slack");
        win.is_urgent = true;
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        let infos = build_dyn_workspace_infos(&workspaces, &[win], &config);

        assert!(infos[0].is_urgent);
    }

    #[test]
    fn scratchpad_keys_mirror_their_scratchpad() {
        let mut config = default_test_config();
        for (ch, name) in [('t', "git"), ('e', "notes"), ('x', "missing")] {
            config.scratchpads.insert(ch, name.to_string());
        }
        config.workspace_names.insert('e', "Scratch".to_string());
        let pad = |name: &str, window_count, is_visible| backend::Scratchpad {
            name: name.to_string(),
            window_count,
            is_visible,
            is_urgent: false,
        };
        let pads = [pad("git", 2, true), pad("notes", 0, false)];
        let live = [test_workspace(1, Some("dyn-t"), true)];

        let map = build_full_keyboard_info(&live, &[], &pads, &config);
        let git = &map[&'t'];
        assert!(git.is_static && git.is_active && !git.is_empty && !git.is_uncreated);
        assert_eq!(git.name.as_deref(), Some("git"));
        // Nothing to focus or preview: it is no workspace.
        assert_eq!(git.ws_id, None);
        assert!(!key_disabled(git, Mode::Normal));
        assert!(!key_disabled(git, Mode::MoveWindow));
        assert!(key_disabled(git, Mode::Delete));

        let notes = &map[&'e'];
        assert!(notes.is_empty && !notes.is_active);
        assert_eq!(notes.name.as_deref(), Some("Scratch"));
        assert!(key_disabled(&map[&'x'], Mode::Normal));
    }

    #[test]
    fn static_infos_excludes_pinned_workspaces() {
        let workspaces = vec![
            test_workspace(1, Some("01"), true),
            test_workspace(2, Some("browser"), false),
        ];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "01".to_string());

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
    }

    #[test]
    fn static_infos_excludes_pinned_workspaces_ignoring_case() {
        let workspaces = vec![
            test_workspace(1, Some("Mail"), true),
            test_workspace(2, Some("browser"), false),
        ];
        let mut config = default_test_config();
        config.static_workspaces.insert('q', "mail".to_string());

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
    }

    // --- build_static_workspace_infos ---

    #[test]
    fn static_infos_filters_out_dynamic() {
        let workspaces = vec![
            test_workspace(1, Some("dyn-a"), true),
            test_workspace(2, Some("browser"), false),
            test_workspace(3, Some("dyn-b"), false),
        ];
        let config = default_test_config();
        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
    }

    #[test]
    fn lookalike_name_is_static_not_dynamic() {
        let workspaces = vec![test_workspace(1, Some("dyn-alpha"), true)];
        let config = default_test_config();

        let static_infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(static_infos.len(), 1);
        assert_eq!(static_infos[0].name, "dyn-alpha");

        let dyn_infos = build_dyn_workspace_infos(&workspaces, &[], &config);
        assert!(dyn_infos.is_empty());
    }

    #[test]
    fn static_infos_only_focused_output() {
        let mut ws1 = test_workspace(1, Some("browser"), true);
        ws1.output = Some("DP-1".to_string());
        let mut ws2 = test_workspace(2, Some("mail"), false);
        ws2.output = Some("HDMI-1".to_string());
        let workspaces = vec![ws1, ws2];
        let config = default_test_config();

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
    }

    #[test]
    fn static_infos_unnamed_falls_back_to_idx() {
        let mut ws = test_workspace(1, None, true);
        ws.idx = 3;
        let workspaces = vec![ws];
        let config = default_test_config();

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "3");
        assert_eq!(infos[0].id, 1);
    }

    #[test]
    fn static_infos_urgency_from_workspace_flag() {
        let mut ws = test_workspace(1, Some("browser"), true);
        ws.is_urgent = true;
        let config = default_test_config();

        let infos = build_static_workspace_infos(&[ws], &[], &config);
        assert!(infos[0].is_urgent);
    }

    #[test]
    fn static_infos_urgency_from_windows() {
        let workspaces = vec![test_workspace(1, Some("browser"), true)];
        let mut win = test_window(100, 1, "firefox");
        win.is_urgent = true;
        let config = default_test_config();

        let infos = build_static_workspace_infos(&workspaces, &[win], &config);
        assert_eq!(infos.len(), 1);
        assert!(infos[0].is_urgent);
    }

    #[test]
    fn static_infos_empty_when_all_dynamic() {
        let workspaces = vec![
            test_workspace(1, Some("dyn-a"), true),
            test_workspace(2, Some("dyn-b"), false),
        ];
        let config = default_test_config();
        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert!(infos.is_empty());
    }

    #[test]
    fn static_infos_focused_and_active() {
        let mut ws1 = test_workspace(1, Some("browser"), true);
        ws1.is_active = true;
        let mut ws2 = test_workspace(2, Some("mail"), false);
        ws2.is_active = true;
        let workspaces = vec![ws1, ws2];
        let config = default_test_config();

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 2);
        assert!(infos[0].is_focused);
        assert!(!infos[0].is_active); // focused trumps active
        assert!(!infos[1].is_focused);
        assert!(infos[1].is_active);
    }

    #[test]
    fn static_infos_empty_without_windows() {
        let workspaces = vec![
            test_workspace(1, Some("browser"), true),
            test_workspace(2, Some("mail"), false),
        ];
        let windows = vec![test_window(100, 1, "firefox")];
        let config = default_test_config();

        let infos = build_static_workspace_infos(&workspaces, &windows, &config);
        assert!(!infos[0].is_empty); // has a window
        assert!(infos[1].is_empty); // no windows
    }

    #[test]
    fn static_infos_hide_empty_filters_windowless() {
        let workspaces = vec![
            test_workspace(1, Some("browser"), true),
            test_workspace(2, Some("mail"), false),
        ];
        let windows = vec![test_window(100, 1, "firefox")];
        let mut config = default_test_config();
        config.hide_empty_static = true;

        let infos = build_static_workspace_infos(&workspaces, &windows, &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
    }

    #[test]
    fn static_infos_hide_empty_keeps_focused() {
        let workspaces = vec![
            test_workspace(1, Some("browser"), true),
            test_workspace(2, Some("mail"), false),
        ];
        let mut config = default_test_config();
        config.hide_empty_static = true;

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "browser");
        assert!(infos[0].is_focused);
    }

    #[test]
    fn static_infos_hide_empty_keeps_urgent() {
        let mut urgent_ws = test_workspace(2, Some("mail"), false);
        urgent_ws.is_urgent = true;
        let workspaces = vec![test_workspace(1, Some("browser"), true), urgent_ws];
        let mut config = default_test_config();
        config.hide_empty_static = true;

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert_eq!(infos.len(), 2);
        assert!(infos[1].is_urgent);
    }

    #[test]
    fn static_infos_hide_empty_can_empty_the_row() {
        // Focused elsewhere (dyn workspace) → every empty static hides.
        let workspaces = vec![
            test_workspace(1, Some("dyn-a"), true),
            test_workspace(2, Some("mail"), false),
            test_workspace(3, Some("scratch"), false),
        ];
        let mut config = default_test_config();
        config.hide_empty_static = true;

        let infos = build_static_workspace_infos(&workspaces, &[], &config);
        assert!(infos.is_empty());
    }

    // --- GridModel ---

    #[test]
    fn grid_model_ignores_window_titles() {
        let workspaces = vec![test_workspace(10, Some("dyn-a"), true)];
        let config = default_test_config();
        let titled = |title: &str| {
            let mut window = crate::test_helpers::test_window(1, 10, "kitty");
            window.title = Some(title.to_string());
            GridModel::new(&workspaces, &[window.into()], Ok(Vec::new()), &config)
        };
        assert_eq!(titled("~"), titled("~/src"));
    }

    #[test]
    fn grid_model_tracks_only_the_app_a_card_shows() {
        let mut workspaces = [test_workspace(10, Some("dyn-a"), true)];
        workspaces[0].active_window_id = Some(1);
        let config = default_test_config();
        let with = |workspaces: &[backend::Workspace], active: &str, other: &str| {
            let windows = [test_window(2, 10, other), test_window(1, 10, active)];
            GridModel::new(workspaces, &windows, Ok(Vec::new()), &config)
        };
        let before = with(&workspaces, "kitty", "slack");
        assert_eq!(before, with(&workspaces, "kitty", "firefox"));
        assert_ne!(before, with(&workspaces, "firefox", "slack"));
        // A titled card names no app.
        workspaces[0].name = Some("dyn-a Title".to_string());
        assert_eq!(
            with(&workspaces, "kitty", "slack"),
            with(&workspaces, "firefox", "slack")
        );
    }

    #[test]
    fn grid_model_counts_windows_only_on_unnamed_static_cards() {
        let config = default_test_config();
        let with = |name: Option<&str>, count: u64| {
            let windows: Vec<_> = (1..=count).map(|id| test_window(id, 10, "kitty")).collect();
            let workspaces = [test_workspace(10, name, true)];
            GridModel::new(&workspaces, &windows, Ok(Vec::new()), &config)
        };
        assert_eq!(with(Some("web"), 1), with(Some("web"), 2));
        assert_ne!(with(None, 1), with(None, 2));
    }

    #[test]
    fn grid_model_tracks_window_moves() {
        let workspaces = vec![
            test_workspace(10, Some("dyn-a"), true),
            test_workspace(20, Some("dyn-b"), false),
        ];
        let config = default_test_config();
        let on = |ws_id| {
            GridModel::new(
                &workspaces,
                &[test_window(1, ws_id, "kitty")],
                Ok(Vec::new()),
                &config,
            )
        };
        assert_ne!(on(10), on(20));
    }

    #[test]
    fn grid_model_keeps_the_workspaces_without_scratchpads() {
        let workspaces = vec![test_workspace(10, Some("dyn-a"), true)];
        let mut config = default_test_config();
        config.scratchpads.insert('t', "git".to_string());
        let grid = GridModel::new(&workspaces, &[], Err(anyhow::anyhow!("no reply")), &config);
        assert!(!grid.keyboard[&'a'].is_uncreated);
        assert!(key_disabled(&grid.keyboard[&'t'], Mode::Normal));
        assert_eq!(grid.scratchpad_error.as_deref(), Some("no reply"));
    }

    #[test]
    fn grid_model_notes_multiple_outputs() {
        let config = default_test_config();
        let mut other = test_workspace(20, Some("dyn-b"), false);
        let workspaces = vec![test_workspace(10, Some("dyn-a"), true), other.clone()];
        assert!(!GridModel::new(&workspaces, &[], Ok(Vec::new()), &config).multi_output);
        other.output = Some("HDMI-A-1".to_string());
        let workspaces = vec![test_workspace(10, Some("dyn-a"), true), other];
        assert!(GridModel::new(&workspaces, &[], Ok(Vec::new()), &config).multi_output);
        assert!(!GridModel::new(&[], &[], Ok(Vec::new()), &config).multi_output);
    }

    // --- key_disabled ---

    fn live_key(ch: char) -> DynWorkspaceInfo {
        DynWorkspaceInfo {
            is_uncreated: false,
            ws_id: Some(1),
            ..DynWorkspaceInfo::uncreated(ch)
        }
    }

    /// A pinned key whose target exists (empty) or is missing.
    fn pinned_key(exists: bool) -> DynWorkspaceInfo {
        DynWorkspaceInfo {
            is_static: true,
            is_uncreated: !exists,
            is_empty: exists,
            ws_id: exists.then_some(5),
            ..DynWorkspaceInfo::uncreated('q')
        }
    }

    #[test]
    fn key_disabled_switch_only_missing_pinned_target() {
        assert!(!key_disabled(
            &DynWorkspaceInfo::uncreated('a'),
            Mode::Normal
        ));
        assert!(key_disabled(&pinned_key(false), Mode::Normal));
        assert!(!key_disabled(&pinned_key(true), Mode::Normal));
        assert!(!key_disabled(&live_key('a'), Mode::Normal));
    }

    #[test]
    fn key_disabled_move_window_focused_or_missing_target() {
        let focused = DynWorkspaceInfo {
            is_focused: true,
            ..live_key('a')
        };
        assert!(!key_disabled(
            &DynWorkspaceInfo::uncreated('a'),
            Mode::MoveWindow
        ));
        assert!(key_disabled(&focused, Mode::MoveWindow));
        assert!(!key_disabled(&live_key('b'), Mode::MoveWindow));
        assert!(key_disabled(&pinned_key(false), Mode::MoveWindow));
        assert!(!key_disabled(&pinned_key(true), Mode::MoveWindow));
    }

    #[test]
    fn key_disabled_delete_uncreated_or_pinned() {
        assert!(key_disabled(
            &DynWorkspaceInfo::uncreated('a'),
            Mode::Delete
        ));
        assert!(key_disabled(&pinned_key(true), Mode::Delete));
        assert!(!key_disabled(&live_key('a'), Mode::Delete));
    }

    fn card_state() -> CardState {
        CardState {
            is_static: false,
            is_focused: false,
            is_active: false,
            is_urgent: false,
            is_uncreated: false,
            is_empty: false,
            is_disabled: false,
            is_confirm: false,
        }
    }

    #[test]
    fn card_classes_occupied_dynamic() {
        assert_eq!(
            card_classes(&card_state()),
            ["workspace-card", "dynamic", "occupied"]
        );
    }

    #[test]
    fn card_classes_focused_implies_active() {
        let state = CardState {
            is_focused: true,
            ..card_state()
        };
        assert_eq!(
            card_classes(&state),
            ["workspace-card", "dynamic", "focused", "active", "occupied"]
        );
    }

    #[test]
    fn card_classes_active_on_other_output() {
        // style.css outlines .active and fills only .focused.
        let state = CardState {
            is_active: true,
            ..card_state()
        };
        assert_eq!(
            card_classes(&state),
            ["workspace-card", "dynamic", "active", "occupied"]
        );
    }

    #[test]
    fn card_classes_uncreated_is_not_empty() {
        let state = CardState {
            is_uncreated: true,
            is_empty: true,
            is_disabled: true,
            ..card_state()
        };
        assert_eq!(
            card_classes(&state),
            ["workspace-card", "dynamic", "uncreated", "disabled"]
        );
    }

    #[test]
    fn card_classes_confirm() {
        let state = CardState {
            is_confirm: true,
            ..card_state()
        };
        assert_eq!(
            card_classes(&state),
            ["workspace-card", "dynamic", "occupied", "confirm"]
        );
    }

    #[test]
    fn card_classes_static_empty_urgent() {
        let state = CardState {
            is_static: true,
            is_urgent: true,
            is_empty: true,
            ..card_state()
        };
        assert_eq!(
            card_classes(&state),
            ["workspace-card", "static", "urgent", "empty"]
        );
    }
}
