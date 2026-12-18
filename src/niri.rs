use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context};
use niri_ipc::socket::Socket;
use niri_ipc::{Action, Event, Request, Response, Window, Workspace, WorkspaceReferenceArg};

use crate::backend::{OverlayEvent, PendingDelete, WorkspaceSelector};
use crate::cleanup::{self, wait_until_closed, Removable, Spares, CLOSE_TIMEOUT};
use crate::events::{self, Stream};
use crate::programs::{self, match_apps, Openings};

/// Transport for niri IPC requests.
///
/// Implemented by [`SocketClient`] for the real compositor socket; tests use
/// a scripted mock to assert the exact request sequence.
pub trait NiriClient {
    fn send(&mut self, request: Request) -> anyhow::Result<Response>;
}

/// [`NiriClient`] that opens a fresh connection to the niri socket per request.
pub struct SocketClient;

impl NiriClient for SocketClient {
    fn send(&mut self, request: Request) -> anyhow::Result<Response> {
        let mut socket = Socket::connect().context("failed to connect to niri")?;
        socket
            .send(request)
            .context("failed to send request")?
            .map_err(|msg| anyhow::anyhow!(msg))
    }
}

fn send_action_with(client: &mut impl NiriClient, action: Action) -> anyhow::Result<()> {
    match client.send(Request::Action(action))? {
        Response::Handled => Ok(()),
        other => bail!("unexpected response: {other:?}"),
    }
}

fn send_action(action: Action) -> anyhow::Result<()> {
    send_action_with(&mut SocketClient, action)
}

/// Focus an existing workspace by id (no creation).
///
/// niri answers `Handled` even when no workspace has that id.
pub fn focus_workspace_by_id(id: u64) -> anyhow::Result<()> {
    send_action(Action::FocusWorkspace {
        reference: WorkspaceReferenceArg::Id(id),
    })
}

/// Whether two workspace names match the way niri matches them: ASCII case-insensitively.
pub fn same_workspace_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn workspace_id_by_name_with(client: &mut impl NiriClient, name: &str) -> anyhow::Result<u64> {
    list_workspaces_with(client)?
        .iter()
        .find(|w| {
            w.name
                .as_deref()
                .is_some_and(|n| same_workspace_name(n, name))
        })
        .map(|w| w.id)
        .with_context(|| format!("workspace '{name}' not found"))
}

/// Id of the existing workspace named `name`, matched like niri matches names.
///
/// # Errors
/// When no workspace has that name.
pub fn workspace_id_by_name(name: &str) -> anyhow::Result<u64> {
    workspace_id_by_name_with(&mut SocketClient, name)
}

/// The focused workspace's active window: what `window_id: None` would move.
///
/// Layout-based, so it stays valid while the overlay holds keyboard focus.
fn focused_window_id(workspaces: &[Workspace]) -> anyhow::Result<u64> {
    workspaces
        .iter()
        .find(|w| w.is_focused)
        .and_then(|w| w.active_window_id)
        .context("no focused window to move")
}

fn list_workspaces_with(client: &mut impl NiriClient) -> anyhow::Result<Vec<Workspace>> {
    match client.send(Request::Workspaces)? {
        Response::Workspaces(mut workspaces) => {
            workspaces.sort_by(|a, b| a.output.cmp(&b.output).then(a.idx.cmp(&b.idx)));
            Ok(workspaces)
        }
        other => bail!("unexpected response: {other:?}"),
    }
}

pub fn list_workspaces() -> anyhow::Result<Vec<Workspace>> {
    list_workspaces_with(&mut SocketClient)
}

/// Find a workspace by prefix and key character.
///
/// Matches workspaces whose name starts with `{prefix}{ch}` followed by end-of-string
/// or a space (for titled workspaces like `"dyn-a My Project"`).
fn find_workspace_by_char<'a>(
    workspaces: &'a [Workspace],
    prefix: &str,
    ch: char,
) -> Option<&'a Workspace> {
    workspaces.iter().find(|w| {
        w.name
            .as_deref()
            .and_then(|n| crate::config::parse_dynamic_name(n, prefix))
            .is_some_and(|(key, _)| key == ch)
    })
}

/// Whether the dynamic workspace for `ch` exists, titled or not.
pub fn dynamic_workspace_exists(prefix: &str, ch: char) -> anyhow::Result<bool> {
    Ok(find_workspace_by_char(&list_workspaces()?, prefix, ch).is_some())
}

/// Get the full name of an existing workspace matched by prefix+char.
fn find_workspace_name(workspaces: &[Workspace], prefix: &str, ch: char) -> Option<String> {
    find_workspace_by_char(workspaces, prefix, ch).and_then(|w| w.name.clone())
}

fn list_windows_with(client: &mut impl NiriClient) -> anyhow::Result<Vec<Window>> {
    match client.send(Request::Windows)? {
        Response::Windows(windows) => Ok(windows),
        other => bail!("unexpected response: {other:?}"),
    }
}

pub fn list_windows() -> anyhow::Result<Vec<Window>> {
    list_windows_with(&mut SocketClient)
}

/// Find the trailing empty workspace on the focused output.
///
/// Target it by id: focus can move between IPC calls.
fn trailing_empty_workspace(workspaces: &[Workspace]) -> anyhow::Result<&Workspace> {
    let focused_output = workspaces
        .iter()
        .find(|w| w.is_focused)
        .and_then(|w| w.output.clone());

    workspaces
        .iter()
        .filter(|w| w.output == focused_output)
        .max_by_key(|w| w.idx)
        .filter(|w| w.name.is_none() && w.active_window_id.is_none())
        .ok_or_else(|| anyhow::anyhow!("no empty workspace available on the focused output"))
}

fn set_workspace_name_by_id(
    client: &mut impl NiriClient,
    id: u64,
    full_name: &str,
) -> anyhow::Result<()> {
    send_action_with(
        client,
        Action::SetWorkspaceName {
            name: full_name.to_string(),
            workspace: Some(WorkspaceReferenceArg::Id(id)),
        },
    )
}

/// Focus the workspace for `ch`, or create it as `full_name` when none exists.
///
/// Existing workspaces are found by prefix+char, so titled names match.
/// Returns the created workspace's id, or `None` when an existing one was focused.
fn focus_or_create_impl(
    client: &mut impl NiriClient,
    prefix: &str,
    ch: char,
    full_name: &str,
) -> anyhow::Result<Option<u64>> {
    let workspaces = list_workspaces_with(client)?;

    if let Some(existing_name) = find_workspace_name(&workspaces, prefix, ch) {
        send_action_with(
            client,
            Action::FocusWorkspace {
                reference: WorkspaceReferenceArg::Name(existing_name),
            },
        )?;
        return Ok(None);
    }

    // Focus before naming: the cleanup daemon unsets names of empty
    // unfocused dyn workspaces.
    let target_id = trailing_empty_workspace(&workspaces)?.id;
    send_action_with(
        client,
        Action::FocusWorkspace {
            reference: WorkspaceReferenceArg::Id(target_id),
        },
    )?;
    set_workspace_name_by_id(client, target_id, full_name)?;

    Ok(Some(target_id))
}

/// Switch to the workspace for `ch`; when none exists, create it as
/// `full_name` and spawn `commands` (argument vectors) there.
///
/// Returns the created workspace's id (`None` when an existing one was
/// focused) and, when programs spawned, the [`SpawnedPrograms`] for
/// [`place_spawned_windows`].
pub fn switch_workspace(
    prefix: &str,
    ch: char,
    full_name: &str,
    commands: &[Vec<String>],
) -> anyhow::Result<(Option<u64>, Option<SpawnedPrograms>)> {
    switch_workspace_with(&mut SocketClient, prefix, ch, full_name, commands)
}

fn switch_workspace_with(
    client: &mut impl NiriClient,
    prefix: &str,
    ch: char,
    full_name: &str,
    commands: &[Vec<String>],
) -> anyhow::Result<(Option<u64>, Option<SpawnedPrograms>)> {
    let Some(ws_id) = focus_or_create_impl(client, prefix, ch, full_name)? else {
        return Ok((None, None));
    };
    Ok((Some(ws_id), spawn_programs_with(client, ws_id, commands)?))
}

/// Spawn the non-empty `commands` in order for the new workspace `workspace_id`.
///
/// Returns the [`SpawnedPrograms`] to place, or `None` when nothing spawned
/// or the windows open beforehand could not be listed.
fn spawn_programs_with(
    client: &mut impl NiriClient,
    workspace_id: u64,
    commands: &[Vec<String>],
) -> anyhow::Result<Option<SpawnedPrograms>> {
    let commands: Vec<Vec<String>> = commands.iter().filter(|c| !c.is_empty()).cloned().collect();
    if commands.is_empty() {
        return Ok(None);
    }
    // Without this list the user's own windows would pass for the programs'.
    let preexisting = match list_windows_with(client) {
        Ok(windows) => Some(windows.iter().map(|w| w.id).collect()),
        Err(e) => {
            eprintln!(
                "warning: failed to list windows, so program windows stay where they open: {e:#}"
            );
            None
        }
    };
    for command in &commands {
        spawn_with(client, command).with_context(|| format!("failed to spawn '{}'", command[0]))?;
    }
    Ok(preexisting.map(|preexisting| SpawnedPrograms {
        workspace_id,
        commands,
        preexisting,
    }))
}

/// Have niri spawn `command`, an argument vector (no shell involved).
///
/// The window opens on whichever workspace is focused when it maps.
pub(crate) fn spawn_with(client: &mut impl NiriClient, command: &[String]) -> anyhow::Result<()> {
    send_action_with(
        client,
        Action::Spawn {
            command: command.to_vec(),
        },
    )
}

/// Programs spawned on a new workspace: their windows belong there, with
/// columns in `commands` order.
#[derive(Debug)]
pub struct SpawnedPrograms {
    workspace_id: u64,
    /// Non-empty argument vectors, in the desired column order.
    commands: Vec<Vec<String>>,
    /// Every window open before the spawn, so none of the programs'.
    preexisting: HashSet<u64>,
}

/// Poll budgets for [`place_spawned_windows`], counted in window listings.
struct PlacementTiming {
    poll_interval: Duration,
    /// Pause after each focus or move so niri applies it before the next.
    action_delay: Duration,
    /// Listings spent waiting for every program's window to appear.
    appear_polls: u32,
    /// Listings before the columns are ordered, including those waiting for
    /// the windows to settle.
    settle_polls: u32,
    /// Listings in all while a program has no window yet.
    watch_polls: u32,
}

/// 5 s for the windows to appear, 8 s until the columns are ordered, 15 s
/// for a slow program's window.
const PLACEMENT_TIMING: PlacementTiming = PlacementTiming {
    poll_interval: Duration::from_millis(200),
    action_delay: Duration::from_millis(50),
    appear_polls: 25,
    settle_polls: 40,
    watch_polls: 75,
};

/// Unchanged listings in a row that count as settled: apps like VS Code
/// remap and resize during startup.
const STABLE_POLLS: u32 = 3;

/// Watch for the programs' windows. One that opens on another workspace,
/// because the user switched away, is moved to the programs' workspace
/// without focus; with two or more programs, the columns are then put in
/// command order unless the user has left the workspace.
///
/// Blocks until every program has a window, for up to 15 s, and returns the
/// programs that opened none because they are not installed. Best-effort:
/// logs errors to stderr since the overlay is already closed.
pub fn place_spawned_windows(programs: &SpawnedPrograms) -> Vec<String> {
    match place_windows_impl(&mut SocketClient, programs, &PLACEMENT_TIMING) {
        Ok(openings) => openings.missing(&programs.commands, programs::is_missing),
        Err(e) => {
            eprintln!("warning: failed to place program windows: {e}");
            Vec::new()
        }
    }
}

fn new_workspace_windows(windows: &[Window], ws_id: u64) -> impl Iterator<Item = &Window> {
    windows
        .iter()
        .filter(move |w| w.workspace_id == Some(ws_id))
}

fn place_windows_impl(
    client: &mut impl NiriClient,
    programs: &SpawnedPrograms,
    timing: &PlacementTiming,
) -> anyhow::Result<Openings<u64>> {
    let mut watch = Watch::new(programs);
    let windows = watch.appeared_windows(client, timing)?;
    if programs.commands.len() >= 2 {
        let windows = watch.settled_windows(client, timing, windows)?;
        order_columns(client, programs, &windows, timing.action_delay)?;
    }
    while !watch.all_claimed && watch.polls < timing.watch_polls {
        thread::sleep(timing.poll_interval);
        watch.poll(client)?;
    }
    Ok(watch.openings)
}

/// Put the columns of `windows`, those on the programs' workspace, in
/// command order.
fn order_columns(
    client: &mut impl NiriClient,
    programs: &SpawnedPrograms,
    windows: &[Window],
    action_delay: Duration,
) -> anyhow::Result<()> {
    if windows.is_empty() {
        return Ok(());
    }
    let ordered = match_windows(&programs.commands, windows);
    for (command, slot) in programs.commands.iter().zip(&ordered) {
        if slot.is_none() {
            eprintln!(
                "warning: no window matched `{}`, leaving its column in place",
                shell_words::join(command)
            );
        }
    }
    apply_column_order(client, programs.workspace_id, &ordered, action_delay)
}

/// The window listings of one placement, each followed by moving the
/// programs' stray windows to their workspace.
struct Watch<'a> {
    programs: &'a SpawnedPrograms,
    polls: u32,
    /// The programs' windows that were on the workspace or moved there. They
    /// are never moved again, so one the user moves away stays there.
    placed: HashSet<u64>,
    /// Whether every program had a window at the last listing.
    all_claimed: bool,
    openings: Openings<u64>,
}

impl<'a> Watch<'a> {
    fn new(programs: &'a SpawnedPrograms) -> Self {
        Self {
            programs,
            polls: 0,
            placed: HashSet::new(),
            all_claimed: false,
            openings: Openings::new(),
        }
    }

    fn poll(&mut self, client: &mut impl NiriClient) -> anyhow::Result<Vec<Window>> {
        let windows = list_windows_with(client)?;
        self.polls += 1;
        self.claim_strays(client, &windows);
        Ok(windows)
    }

    /// Pair the programs with new windows, and move each paired window that
    /// opened on another workspace to theirs without focusing it.
    fn claim_strays(&mut self, client: &mut impl NiriClient, windows: &[Window]) {
        let ws_id = self.programs.workspace_id;
        let mut candidates: Vec<Window> = windows
            .iter()
            .filter(|w| !self.programs.preexisting.contains(&w.id))
            .cloned()
            .collect();
        // A window in place keeps its program from a stray, such as one the user opened.
        candidates.sort_by_key(|w| !(w.workspace_id == Some(ws_id) || self.placed.contains(&w.id)));
        let slots = match_windows(&self.programs.commands, &candidates);
        self.all_claimed = slots.iter().all(Option::is_some);
        let in_place = new_workspace_windows(&candidates, ws_id).map(|w| w.id);
        self.openings.note(in_place, &slots);

        for window in candidates.iter().filter(|w| slots.contains(&Some(w.id))) {
            if !self.placed.insert(window.id) || window.workspace_id == Some(ws_id) {
                continue;
            }
            let action = Action::MoveWindowToWorkspace {
                window_id: Some(window.id),
                reference: WorkspaceReferenceArg::Id(ws_id),
                focus: false,
            };
            if let Err(e) = send_action_with(client, action) {
                eprintln!(
                    "warning: failed to move window {} to its workspace: {e:#}",
                    window.id
                );
            }
        }
    }

    /// Poll until a window per program is on the workspace or the appear
    /// budget runs out; returns the last listing.
    fn appeared_windows(
        &mut self,
        client: &mut impl NiriClient,
        timing: &PlacementTiming,
    ) -> anyhow::Result<Vec<Window>> {
        let ws_id = self.programs.workspace_id;
        loop {
            let windows = self.poll(client)?;
            if new_workspace_windows(&windows, ws_id).count() >= self.programs.commands.len()
                || self.polls >= timing.appear_polls
            {
                return Ok(windows);
            }
            thread::sleep(timing.poll_interval);
        }
    }

    /// The windows on the workspace once the set, starting from `windows`,
    /// stayed unchanged for [`STABLE_POLLS`] listings (or the settle budget
    /// ran out).
    fn settled_windows(
        &mut self,
        client: &mut impl NiriClient,
        timing: &PlacementTiming,
        mut windows: Vec<Window>,
    ) -> anyhow::Result<Vec<Window>> {
        let ws_id = self.programs.workspace_id;
        let ids = |windows: &[Window]| -> HashSet<u64> {
            new_workspace_windows(windows, ws_id)
                .map(|w| w.id)
                .collect()
        };

        let mut last_ids = ids(&windows);
        let mut stable = 0;
        while stable < STABLE_POLLS && self.polls < timing.settle_polls {
            thread::sleep(timing.poll_interval);
            windows = self.poll(client)?;
            let current_ids = ids(&windows);
            if current_ids == last_ids {
                stable += 1;
            } else {
                last_ids = current_ids;
                stable = 0;
            }
        }

        Ok(new_workspace_windows(&windows, ws_id).cloned().collect())
    }
}

fn focused_workspace_id(client: &mut impl NiriClient) -> anyhow::Result<Option<u64>> {
    Ok(list_workspaces_with(client)?
        .iter()
        .find(|w| w.is_focused)
        .map(|w| w.id))
}

fn focused_window_with(client: &mut impl NiriClient) -> anyhow::Result<Option<Window>> {
    match client.send(Request::FocusedWindow)? {
        Response::FocusedWindow(window) => Ok(window),
        other => bail!("unexpected response: {other:?}"),
    }
}

/// Move the column of each `ordered` window to its 1-based slot on
/// workspace `ws_id`, then give focus back to the window that had it.
///
/// Stops as soon as the user is on another workspace: niri can only move the
/// focused column, and focusing a window would pull them back. Skips windows
/// that are gone, floating, or already in their slot.
fn apply_column_order(
    client: &mut impl NiriClient,
    ws_id: u64,
    ordered: &[Option<u64>],
    action_delay: Duration,
) -> anyhow::Result<()> {
    let restore = focused_window_with(client)?
        .filter(|w| w.workspace_id == Some(ws_id))
        .map(|w| w.id);
    let mut focus_moved = false;

    for (i, id) in ordered.iter().enumerate() {
        let Some(id) = *id else { continue };
        // Narrows the race with a user switching away, but cannot close it.
        if focused_workspace_id(client)? != Some(ws_id) {
            return Ok(());
        }
        // Earlier moves shift columns, so read the current layout.
        let column = list_windows_with(client)?
            .iter()
            .find(|w| w.id == id && w.workspace_id == Some(ws_id))
            .and_then(|w| w.layout.pos_in_scrolling_layout)
            .map(|(column, _)| column);
        if column.is_none_or(|column| column == i + 1) {
            continue;
        }

        if let Err(e) = send_action_with(client, Action::FocusWindow { id }) {
            eprintln!("warning: failed to focus window {id}: {e}");
            continue;
        }
        focus_moved = true;
        thread::sleep(action_delay);
        // niri clamps the index to the column count.
        if let Err(e) = send_action_with(client, Action::MoveColumnToIndex { index: i + 1 }) {
            eprintln!("warning: failed to move column to index {}: {e}", i + 1);
        }
        thread::sleep(action_delay);
    }

    if let Some(id) = restore.filter(|_| focus_moved) {
        if focused_workspace_id(client)? == Some(ws_id) {
            send_action_with(client, Action::FocusWindow { id })?;
        }
    }
    Ok(())
}

/// [`match_apps`] for niri's windows; one without an app id never matches.
fn match_windows(commands: &[Vec<String>], windows: &[Window]) -> Vec<Option<u64>> {
    let windows = windows
        .iter()
        .filter_map(|w| Some((w.id, w.app_id.as_deref()?)));
    match_apps(commands, windows)
}

/// Move a window to an existing workspace by id; `None` moves the focused
/// window. With `follow`, focus goes along with a focused window.
pub fn move_window_to_workspace_by_id(
    id: u64,
    window_id: Option<u64>,
    follow: bool,
) -> anyhow::Result<()> {
    send_action(Action::MoveWindowToWorkspace {
        window_id,
        reference: WorkspaceReferenceArg::Id(id),
        focus: follow,
    })
}

/// Move a window to a workspace, creating it as `full_name` if it doesn't
/// exist; `None` moves the focused window. With `follow`, focus goes along
/// with a focused window; otherwise it stays on the current workspace.
///
/// Returns whether a new workspace was named.
///
/// # Errors
/// When `window_id` is `None` and no window is focused; nothing is created then.
pub fn move_window_to_workspace(
    prefix: &str,
    ch: char,
    full_name: &str,
    window_id: Option<u64>,
    follow: bool,
) -> anyhow::Result<bool> {
    move_window_impl(&mut SocketClient, prefix, ch, full_name, window_id, follow)
}

fn move_window_impl(
    client: &mut impl NiriClient,
    prefix: &str,
    ch: char,
    full_name: &str,
    window_id: Option<u64>,
    follow: bool,
) -> anyhow::Result<bool> {
    let workspaces = list_workspaces_with(client)?;
    let window_id = match window_id {
        Some(id) => id,
        // Before naming: niri takes a windowless move as a no-op, leaving an empty named workspace.
        None => focused_window_id(&workspaces)?,
    };

    let existing = find_workspace_name(&workspaces, prefix, ch);
    let created = existing.is_none();
    let reference = if let Some(existing) = existing {
        WorkspaceReferenceArg::Name(existing)
    } else {
        // Naming by id needs no focus change, so the focused window — the one
        // the user intends to move — stays focused throughout. Moving by id
        // keeps working even if a concurrent cleanup unsets the fresh name.
        let target_id = trailing_empty_workspace(&workspaces)?.id;
        set_workspace_name_by_id(client, target_id, full_name)?;
        WorkspaceReferenceArg::Id(target_id)
    };

    send_action_with(
        client,
        Action::MoveWindowToWorkspace {
            window_id: Some(window_id),
            reference,
            focus: follow,
        },
    )?;
    Ok(created)
}

/// Move the dynamic workspace for `ch` onto the focused output, unless it is
/// already there or does not exist. niri places it after that output's
/// active workspace without focusing it, and keeps it there when its old
/// output reconnects.
pub fn move_workspace_to_focused_output(prefix: &str, ch: char) -> anyhow::Result<()> {
    move_workspace_to_focused_output_impl(&mut SocketClient, prefix, ch)
}

fn move_workspace_to_focused_output_impl(
    client: &mut impl NiriClient,
    prefix: &str,
    ch: char,
) -> anyhow::Result<()> {
    let workspaces = list_workspaces_with(client)?;
    let focused_output = workspaces
        .iter()
        .find(|w| w.is_focused)
        .and_then(|w| w.output.as_deref());
    let (Some(output), Some(ws)) = (
        focused_output,
        find_workspace_by_char(&workspaces, prefix, ch),
    ) else {
        return Ok(());
    };
    if ws.output.as_deref() == Some(output) {
        return Ok(());
    }
    send_action_with(
        client,
        Action::MoveWorkspaceToMonitor {
            output: output.to_string(),
            reference: Some(WorkspaceReferenceArg::Id(ws.id)),
        },
    )
}

/// Whether a workspace other than `except_id` is named `name`, as niri compares names.
fn name_taken(workspaces: &[Workspace], except_id: u64, name: &str) -> bool {
    workspaces.iter().any(|w| {
        w.id != except_id
            && w.name
                .as_deref()
                .is_some_and(|n| same_workspace_name(n, name))
    })
}

/// Set the title of an existing dynamic workspace, or clear it when `title`
/// is `None` or blank. The key stays; surrounding whitespace is trimmed.
///
/// Returns the workspace's key.
///
/// # Errors
/// When the workspace does not exist or is not dynamic, when another
/// workspace already has the new name (niri would ignore the rename), or
/// when an IPC call fails.
pub fn retitle_workspace(
    prefix: &str,
    target: WorkspaceSelector,
    title: Option<&str>,
) -> anyhow::Result<char> {
    // The recorded directory belongs to the workspace, not its title.
    let before = workspace_name_for(prefix, target)?;
    let ch = retitle_workspace_impl(&mut SocketClient, prefix, target, title)?;
    if let Some(old) = before {
        let new = crate::config::workspace_name_with_title(
            prefix,
            ch,
            title.map(str::trim).filter(|t| !t.is_empty()),
        );
        crate::state::retitle(ch, &old, &new);
    }
    Ok(ch)
}

/// The current full name of the workspace `target`, before renaming it.
fn workspace_name_for(prefix: &str, target: WorkspaceSelector) -> anyhow::Result<Option<String>> {
    Ok(match target {
        WorkspaceSelector::Key(ch) => {
            find_workspace_by_char(&list_workspaces()?, prefix, ch).and_then(|w| w.name.clone())
        }
        WorkspaceSelector::Focused => list_workspaces()?
            .iter()
            .find(|w| w.is_focused)
            .and_then(|w| w.name.clone()),
    })
}

fn retitle_workspace_impl(
    client: &mut impl NiriClient,
    prefix: &str,
    target: WorkspaceSelector,
    title: Option<&str>,
) -> anyhow::Result<char> {
    let workspaces = list_workspaces_with(client)?;
    let ws = match target {
        WorkspaceSelector::Key(ch) => find_workspace_by_char(&workspaces, prefix, ch)
            .with_context(|| format!("workspace '{prefix}{ch}' does not exist"))?,
        WorkspaceSelector::Focused => workspaces
            .iter()
            .find(|w| w.is_focused)
            .context("no focused workspace")?,
    };
    let current = ws.name.as_deref().unwrap_or_default();
    let Some((ch, _)) = crate::config::parse_dynamic_name(current, prefix) else {
        if current.is_empty() {
            bail!("the focused workspace has no name, so it is not a dynamic workspace");
        }
        bail!("workspace '{current}' is not a dynamic workspace");
    };

    let title = title.map(str::trim).filter(|t| !t.is_empty());
    let new = crate::config::workspace_name_with_title(prefix, ch, title);
    if new == current {
        return Ok(ch);
    }
    if name_taken(&workspaces, ws.id, &new) {
        bail!("another workspace is already named '{new}'");
    }
    if same_workspace_name(&new, current) {
        // niri ignores a name any workspace holds, itself included, so a
        // change of case goes through the bare name.
        let bare = crate::config::workspace_name(prefix, ch);
        if name_taken(&workspaces, ws.id, &bare) {
            bail!("another workspace is already named '{bare}'");
        }
        set_workspace_name_by_id(client, ws.id, &bare)?;
    }
    set_workspace_name_by_id(client, ws.id, &new)?;
    Ok(ch)
}

/// Process-wide: overlay and forwarded CLI actions run in the daemon, next to
/// its cleanup thread.
pub static SPARES: Spares = Spares::new();

pub struct Cleanup<C>(pub C);

impl<C: NiriClient> cleanup::Source for Cleanup<C> {
    fn subscribe(&mut self, timeout: Duration) -> anyhow::Result<Stream> {
        connect_event_stream(timeout)
    }

    fn may_empty_a_workspace(&self, line: &[u8]) -> bool {
        parse_event(line).is_some_and(|event| triggers_cleanup(&event))
    }

    fn removable(&mut self, prefix: &str) -> anyhow::Result<Vec<Removable>> {
        removable_workspaces(&mut self.0, prefix)
    }

    fn remove(&mut self, prefix: &str, workspace: &Removable) -> anyhow::Result<bool> {
        if !removable_workspaces(&mut self.0, prefix)?.contains(workspace) {
            return Ok(false);
        }
        send_action_with(
            &mut self.0,
            Action::UnsetWorkspaceName {
                reference: Some(WorkspaceReferenceArg::Name(workspace.name.clone())),
            },
        )?;
        // The key is free again; a workspace that reuses it starts without its directory.
        crate::state::forget(workspace.key, &workspace.name);
        Ok(true)
    }

    fn spawn(&mut self, argv: &[String]) -> anyhow::Result<()> {
        spawn_with(&mut self.0, argv)
    }
}

/// The prefix-matching workspaces that are empty, unfocused and inactive.
fn removable_workspaces(
    client: &mut impl NiriClient,
    prefix: &str,
) -> anyhow::Result<Vec<Removable>> {
    let workspaces = list_workspaces_with(client)?;
    let windows = list_windows_with(client)?;

    let window_ws_ids: HashSet<u64> = windows.iter().filter_map(|w| w.workspace_id).collect();

    Ok(workspaces
        .into_iter()
        .filter(|ws| !ws.is_focused && !ws.is_active && !window_ws_ids.contains(&ws.id))
        .filter_map(|ws| {
            let name = ws.name?;
            let (key, _) = crate::config::parse_dynamic_name(&name, prefix)?;
            Some(Removable {
                id: ws.id,
                key,
                cwd: crate::state::lookup(key, &name),
                name,
            })
        })
        .collect())
}

/// Connect to niri and subscribe to the event stream, whose reads time out
/// after `timeout`.
fn connect_event_stream(timeout: Duration) -> anyhow::Result<Stream> {
    let socket_path =
        std::env::var_os(niri_ipc::socket::SOCKET_PATH_ENV).context("NIRI_SOCKET not set")?;
    let stream = UnixStream::connect(socket_path).context("failed to connect to niri")?;
    let mut reader = BufReader::new(stream);

    let mut buf = serde_json::to_string(&Request::EventStream).unwrap();
    buf.push('\n');
    reader.get_mut().write_all(buf.as_bytes())?;

    buf.clear();
    reader.read_line(&mut buf)?;
    let reply: Result<Response, String> =
        serde_json::from_str(&buf).context("failed to parse response")?;
    reply.map_err(|msg| anyhow::anyhow!(msg))?;

    reader
        .get_ref()
        .set_read_timeout(Some(timeout))
        .context("failed to set read timeout")?;
    Ok(Stream::new(Box::new(reader)))
}

/// `None` when the line does not parse, such as a variant from a newer niri.
fn parse_event(line: &[u8]) -> Option<Event> {
    serde_json::from_slice(line).ok()
}

/// Whether an event can leave a dynamic workspace empty and unfocused.
fn triggers_cleanup(event: &Event) -> bool {
    matches!(
        event,
        Event::WindowOpenedOrChanged { .. }
            | Event::WindowClosed { .. }
            | Event::WindowsChanged { .. }
            | Event::WorkspaceActivated { .. }
            | Event::WorkspacesChanged { .. }
    )
}

fn classify_event(event: &Event) -> Option<OverlayEvent> {
    match event {
        Event::WorkspacesChanged { .. }
        | Event::WorkspaceUrgencyChanged { .. }
        | Event::WindowsChanged { .. }
        | Event::WindowOpenedOrChanged { .. }
        | Event::WindowClosed { .. }
        | Event::WindowUrgencyChanged { .. } => Some(OverlayEvent::Structural),
        Event::WorkspaceActivated { .. } | Event::WindowFocusChanged { .. } => {
            Some(OverlayEvent::FocusChanged)
        }
        _ => None,
    }
}

/// Forward overlay-relevant niri events to `on_event` while `alive` is true.
///
/// Intended for a dedicated thread.
pub fn run_overlay_event_stream(alive: &AtomicBool, on_event: &mut dyn FnMut(OverlayEvent)) {
    events::forward_to_overlay(
        alive,
        || connect_event_stream(events::OVERLAY_TIMEOUT),
        |line| classify_event(&parse_event(line?)?),
        on_event,
    );
}

pub fn spawn(command: &[String]) -> anyhow::Result<()> {
    spawn_with(&mut SocketClient, command)
}

const CLOSE_POLL: Duration = Duration::from_millis(100);

/// Ask every window on the workspace for `ch` to close, keeping its name
/// for [`finish_delete`]. The daemon's cleanup leaves it alone meanwhile.
///
/// # Errors
/// When no workspace has key `ch`, or an IPC call fails.
pub fn begin_delete(prefix: &str, ch: char) -> anyhow::Result<PendingDelete> {
    let pending = begin_delete_impl(&mut SocketClient, prefix, ch)?;
    SPARES.spare_closing(pending.id, CLOSE_TIMEOUT);
    Ok(pending)
}

fn begin_delete_impl(
    client: &mut impl NiriClient,
    prefix: &str,
    ch: char,
) -> anyhow::Result<PendingDelete> {
    let workspaces = list_workspaces_with(client)?;
    let ws = find_workspace_by_char(&workspaces, prefix, ch)
        .ok_or_else(|| anyhow::anyhow!("workspace '{prefix}{ch}' not found"))?;
    let ws_id = ws.id;
    let name = ws.name.clone().context("workspace has no name")?;

    let windows = list_windows_with(client)?;
    for win in windows.iter().filter(|w| w.workspace_id == Some(ws_id)) {
        send_action_with(client, Action::CloseWindow { id: Some(win.id) })?;
    }
    Ok(PendingDelete {
        id: ws_id,
        name,
        cwd: None,
    })
}

/// Wait until the pending workspace has no windows, then unset its name.
///
/// Returns whether it did: `false` when the workspace no longer carries the
/// name, because the daemon's cleanup or a rename got there first.
///
/// # Errors
/// When a window is still open after [`CLOSE_TIMEOUT`] (an app asking to
/// save, say), which leaves the name in place, or an IPC call fails.
pub fn finish_delete(pending: &PendingDelete) -> anyhow::Result<bool> {
    finish_delete_impl(&mut SocketClient, pending, CLOSE_POLL, CLOSE_TIMEOUT)
}

fn finish_delete_impl(
    client: &mut impl NiriClient,
    pending: &PendingDelete,
    poll: Duration,
    timeout: Duration,
) -> anyhow::Result<bool> {
    wait_until_closed(&pending.name, timeout, poll, || {
        // Every window counts, so a save prompt opened meanwhile also keeps the name.
        Ok(list_windows_with(client)?
            .iter()
            .filter(|w| w.workspace_id == Some(pending.id))
            .count())
    })?;

    // niri acknowledges unsetting a name that is gone, so check it is still ours.
    let still_named = list_workspaces_with(client)?
        .iter()
        .any(|w| w.id == pending.id && w.name.as_deref() == Some(pending.name.as_str()));
    if !still_named {
        return Ok(false);
    }
    send_action_with(
        client,
        Action::UnsetWorkspaceName {
            reference: Some(WorkspaceReferenceArg::Id(pending.id)),
        },
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::test_helpers::{test_tiled_window, test_window, test_workspace};

    /// Scripted [`NiriClient`] that records every request it receives.
    struct MockClient {
        responses: VecDeque<Response>,
        sent: Vec<Request>,
    }

    impl MockClient {
        fn new(responses: Vec<Response>) -> Self {
            Self {
                responses: responses.into(),
                sent: Vec::new(),
            }
        }
    }

    impl NiriClient for MockClient {
        fn send(&mut self, request: Request) -> anyhow::Result<Response> {
            self.sent.push(request);
            self.responses
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("no scripted response left"))
        }
    }

    #[test]
    fn focus_or_create_focuses_existing_by_full_name() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(vec![test_workspace(1, Some("dyn-a My Project"), false)]),
            Response::Handled,
        ]);

        let created = focus_or_create_impl(&mut client, "dyn-", 'a', "dyn-a").unwrap();

        assert_eq!(created, None);
        assert_eq!(client.sent.len(), 2);
        assert!(matches!(
            &client.sent[1],
            Request::Action(Action::FocusWorkspace {
                reference: WorkspaceReferenceArg::Name(n),
            }) if n == "dyn-a My Project"
        ));
    }

    /// Focused workspace (id 1, idx 1) plus the trailing empty unnamed
    /// workspace (id 2, idx 2) that niri keeps on every output.
    fn workspaces_with_trailing_empty() -> Vec<Workspace> {
        let mut focused = test_workspace(1, Some("browser"), true);
        focused.active_window_id = Some(100);
        let mut empty = test_workspace(2, None, false);
        empty.idx = 2;
        vec![focused, empty]
    }

    #[test]
    fn focus_or_create_focuses_trailing_empty_by_id_then_names() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
        ]);

        let created = focus_or_create_impl(&mut client, "dyn-", 'a', "dyn-a").unwrap();

        assert_eq!(created, Some(2));
        assert_eq!(client.sent.len(), 3);
        // Focus precedes naming so cleanup never sees it named but unfocused.
        assert!(matches!(
            &client.sent[1],
            Request::Action(Action::FocusWorkspace {
                reference: WorkspaceReferenceArg::Id(2),
            })
        ));
        assert!(matches!(
            &client.sent[2],
            Request::Action(Action::SetWorkspaceName {
                name,
                workspace: Some(WorkspaceReferenceArg::Id(2)),
            }) if name == "dyn-a"
        ));
    }

    #[test]
    fn focus_or_create_errors_when_trailing_workspace_not_empty() {
        // Highest-idx workspace on the output is named/occupied — unexpected
        // state, so creation must fail instead of renaming it.
        let mut ws = test_workspace(1, Some("browser"), true);
        ws.active_window_id = Some(100);
        let mut client = MockClient::new(vec![Response::Workspaces(vec![ws])]);

        let err = focus_or_create_impl(&mut client, "dyn-", 'a', "dyn-a").unwrap_err();

        assert!(err.to_string().contains("no empty workspace"));
        assert_eq!(client.sent.len(), 1);
    }

    fn commands(argvs: &[&[&str]]) -> Vec<Vec<String>> {
        argvs
            .iter()
            .map(|argv| argv.iter().map(|word| (*word).to_string()).collect())
            .collect()
    }

    fn is_spawn(request: &Request) -> bool {
        matches!(request, Request::Action(Action::Spawn { .. }))
    }

    #[test]
    fn switch_workspace_creates_then_lists_windows_then_spawns() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
            Response::Windows(vec![test_window(100, 1, "foot")]),
            Response::Handled,
            Response::Handled,
        ]);

        let (created, placement) = switch_workspace_with(
            &mut client,
            "dyn-",
            'a',
            "dyn-a",
            &commands(&[&["foot"], &["kitty"]]),
        )
        .unwrap();

        assert_eq!(created, Some(2));
        let placement = placement.unwrap();
        assert_eq!(placement.workspace_id, 2);
        assert_eq!(placement.commands.len(), 2);
        assert_eq!(placement.preexisting, HashSet::from([100]));
        assert_eq!(client.sent.len(), 6);
        assert!(matches!(
            &client.sent[1],
            Request::Action(Action::FocusWorkspace {
                reference: WorkspaceReferenceArg::Id(2),
            })
        ));
        assert!(matches!(
            &client.sent[2],
            Request::Action(Action::SetWorkspaceName {
                workspace: Some(WorkspaceReferenceArg::Id(2)),
                ..
            })
        ));
        assert!(matches!(&client.sent[3], Request::Windows));
        assert!(matches!(
            &client.sent[4],
            Request::Action(Action::Spawn { command }) if command == &["foot"]
        ));
        assert!(matches!(
            &client.sent[5],
            Request::Action(Action::Spawn { command }) if command == &["kitty"]
        ));
    }

    #[test]
    fn switch_workspace_existing_spawns_nothing() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(vec![test_workspace(1, Some("dyn-a"), false)]),
            Response::Handled,
        ]);

        let (created, placement) = switch_workspace_with(
            &mut client,
            "dyn-",
            'a',
            "dyn-a",
            &commands(&[&["foot"], &["kitty"]]),
        )
        .unwrap();

        assert_eq!(created, None);
        assert!(placement.is_none());
        assert_eq!(client.sent.len(), 2);
        assert!(!client.sent.iter().any(is_spawn));
    }

    #[test]
    fn switch_workspace_places_a_single_program() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
            Response::Windows(vec![]),
            Response::Handled,
        ]);

        let (created, placement) = switch_workspace_with(
            &mut client,
            "dyn-",
            'a',
            "dyn-a",
            &commands(&[&[], &["foot"]]),
        )
        .unwrap();

        assert_eq!(created, Some(2));
        assert_eq!(placement.unwrap().commands, commands(&[&["foot"]]));
        assert_eq!(client.sent.iter().filter(|r| is_spawn(r)).count(), 1);
    }

    #[test]
    fn switch_workspace_without_programs_lists_no_windows() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
        ]);

        let (created, placement) =
            switch_workspace_with(&mut client, "dyn-", 'a', "dyn-a", &commands(&[&[]])).unwrap();

        assert_eq!(created, Some(2));
        assert!(placement.is_none());
        assert_eq!(client.sent.len(), 3);
    }

    #[test]
    fn switch_workspace_listing_failure_spawns_without_placement() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
            // Not a window list, so the listing fails.
            Response::Handled,
            Response::Handled,
        ]);

        let (created, placement) =
            switch_workspace_with(&mut client, "dyn-", 'a', "dyn-a", &commands(&[&["foot"]]))
                .unwrap();

        assert_eq!(created, Some(2));
        assert!(placement.is_none());
        assert_eq!(client.sent.iter().filter(|r| is_spawn(r)).count(), 1);
    }

    /// Appear within 3 listings, order the columns by 6, stop watching then,
    /// and no waiting.
    const TEST_TIMING: PlacementTiming = PlacementTiming {
        poll_interval: Duration::ZERO,
        action_delay: Duration::ZERO,
        appear_polls: 3,
        settle_polls: 6,
        watch_polls: 6,
    };

    /// [`TEST_TIMING`], watching for a slow program's window up to 8 listings.
    const WATCH_TIMING: PlacementTiming = PlacementTiming {
        watch_polls: 8,
        ..TEST_TIMING
    };

    /// `argvs` spawned on workspace 2 while the `preexisting` windows were open.
    fn spawned(argvs: &[&[&str]], preexisting: &[u64]) -> SpawnedPrograms {
        SpawnedPrograms {
            workspace_id: 2,
            commands: commands(argvs),
            preexisting: preexisting.iter().copied().collect(),
        }
    }

    /// Place `programs` against `script`, which it must use up.
    fn place(
        programs: &SpawnedPrograms,
        timing: &PlacementTiming,
        script: Vec<Response>,
    ) -> MockClient {
        let mut client = MockClient::new(script);
        place_windows_impl(&mut client, programs, timing).unwrap();
        assert!(
            client.responses.is_empty(),
            "unused: {:?}",
            client.responses
        );
        client
    }

    /// Place `argvs`, spawned on workspace 2 while no window was open, against `script`.
    fn reorder(argvs: &[&[&str]], script: Vec<Response>) -> MockClient {
        place(&spawned(argvs, &[]), &TEST_TIMING, script)
    }

    #[derive(Debug, PartialEq)]
    enum Step {
        Focus(u64),
        Move(usize),
    }

    /// The window focuses and column moves sent, in order.
    fn reorder_steps(sent: &[Request]) -> Vec<Step> {
        sent.iter()
            .filter_map(|request| match request {
                Request::Action(Action::FocusWindow { id }) => Some(Step::Focus(*id)),
                Request::Action(Action::MoveColumnToIndex { index }) => Some(Step::Move(*index)),
                _ => None,
            })
            .collect()
    }

    /// Window listings before the reorder starts acting.
    fn settle_listings(sent: &[Request]) -> usize {
        sent.iter()
            .take_while(|r| !matches!(r, Request::FocusedWindow))
            .filter(|r| matches!(r, Request::Windows))
            .count()
    }

    fn repeat<T: Clone>(item: &T, n: usize) -> impl Iterator<Item = T> + '_ {
        std::iter::repeat_n(item, n).cloned()
    }

    /// Workspace 1 and the new workspace 2, with `focused` focused.
    fn focus_on(focused: u64) -> Response {
        Response::Workspaces(vec![
            test_workspace(1, Some("dyn-b"), focused == 1),
            test_workspace(2, Some("dyn-c"), focused == 2),
        ])
    }

    /// kitty 11 left of foot 10 on workspace 2, plus any `others`.
    fn kitty_then_foot(others: &[Window]) -> Response {
        let mut windows = vec![
            test_tiled_window(11, 2, "kitty", 1),
            test_tiled_window(10, 2, "foot", 2),
        ];
        windows.extend_from_slice(others);
        Response::Windows(windows)
    }

    /// [`kitty_then_foot`] once foot 10 moved to the first column.
    fn foot_then_kitty(others: &[Window]) -> Response {
        let mut windows = vec![
            test_tiled_window(10, 2, "foot", 1),
            test_tiled_window(11, 2, "kitty", 2),
        ];
        windows.extend_from_slice(others);
        Response::Windows(windows)
    }

    #[test]
    fn reorder_moves_windows_into_command_order() {
        let firefox = [test_tiled_window(12, 1, "firefox", 1)];
        let before = kitty_then_foot(&firefox);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&before, 4)
                .chain([
                    Response::FocusedWindow(Some(test_tiled_window(11, 2, "kitty", 1))),
                    focus_on(2),
                    before.clone(),
                    Response::Handled,
                    Response::Handled,
                    focus_on(2),
                    foot_then_kitty(&firefox),
                    focus_on(2),
                    Response::Handled,
                ])
                .collect(),
        );

        assert_eq!(client.sent.len(), 13);
        // Moving foot puts kitty in its slot; kitty then gets its focus back.
        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1), Step::Focus(11)]
        );
    }

    #[test]
    fn reorder_waits_for_a_late_window() {
        let both = kitty_then_foot(&[]);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            std::iter::once(Response::Windows(vec![test_tiled_window(10, 2, "foot", 1)]))
                .chain(repeat(&both, 4))
                .chain([
                    Response::FocusedWindow(None),
                    focus_on(2),
                    both.clone(),
                    Response::Handled,
                    Response::Handled,
                    focus_on(2),
                    foot_then_kitty(&[]),
                ])
                .collect(),
        );

        assert_eq!(settle_listings(&client.sent), 5);
        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1)]
        );
    }

    #[test]
    fn reorder_settles_for_the_windows_that_appeared() {
        let foot = Response::Windows(vec![test_tiled_window(10, 2, "foot", 1)]);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&foot, 6)
                .chain([Response::FocusedWindow(None), focus_on(2), foot.clone()])
                .collect(),
        );

        // The appear budget runs out after 3 listings, then 3 more settle.
        assert_eq!(settle_listings(&client.sent), 6);
        assert_eq!(reorder_steps(&client.sent), []);
    }

    #[test]
    fn reorder_restarts_stability_when_windows_change() {
        let firefox = [test_tiled_window(12, 2, "firefox", 3)];
        let three = kitty_then_foot(&firefox);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&kitty_then_foot(&[]), 2)
                .chain(repeat(&three, 4))
                .chain([
                    Response::FocusedWindow(None),
                    focus_on(2),
                    three.clone(),
                    Response::Handled,
                    Response::Handled,
                    focus_on(2),
                    foot_then_kitty(&firefox),
                ])
                .collect(),
        );

        // Without the reset, the first three listings after the appearance would settle it.
        assert_eq!(settle_listings(&client.sent), 6);
        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1)]
        );
    }

    #[test]
    fn reorder_gives_duplicate_programs_distinct_windows() {
        let windows = Response::Windows(vec![
            test_tiled_window(10, 2, "foot", 2),
            test_tiled_window(11, 2, "foot", 1),
        ]);
        let client = reorder(
            &[&["foot"], &["foot"]],
            repeat(&windows, 4)
                .chain([
                    Response::FocusedWindow(None),
                    focus_on(2),
                    windows.clone(),
                    Response::Handled,
                    Response::Handled,
                    focus_on(2),
                    Response::Windows(vec![
                        test_tiled_window(10, 2, "foot", 1),
                        test_tiled_window(11, 2, "foot", 2),
                    ]),
                ])
                .collect(),
        );

        // Had both matched 10, it would be moved again to slot 2.
        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1)]
        );
    }

    #[test]
    fn reorder_does_nothing_after_user_left() {
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&kitty_then_foot(&[]), 4)
                .chain([
                    Response::FocusedWindow(Some(test_tiled_window(20, 1, "firefox", 1))),
                    focus_on(1),
                ])
                .collect(),
        );

        assert_eq!(reorder_steps(&client.sent), []);
    }

    #[test]
    fn reorder_stops_when_user_leaves_midway() {
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&kitty_then_foot(&[]), 4)
                .chain([
                    Response::FocusedWindow(Some(test_tiled_window(11, 2, "kitty", 1))),
                    focus_on(2),
                    kitty_then_foot(&[]),
                    Response::Handled,
                    Response::Handled,
                    focus_on(1),
                ])
                .collect(),
        );

        // No focus given back either: that would pull the user back.
        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1)]
        );
    }

    #[test]
    fn reorder_skips_windows_already_in_place() {
        let windows = foot_then_kitty(&[]);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&windows, 4)
                .chain([
                    Response::FocusedWindow(Some(test_tiled_window(11, 2, "kitty", 2))),
                    focus_on(2),
                    windows.clone(),
                    focus_on(2),
                    windows.clone(),
                ])
                .collect(),
        );

        assert_eq!(reorder_steps(&client.sent), []);
    }

    #[test]
    fn reorder_skips_floating_windows() {
        let mut floating = test_window(10, 2, "foot");
        floating.is_floating = true;
        let windows = Response::Windows(vec![test_tiled_window(11, 2, "kitty", 1), floating]);
        let client = reorder(
            &[&["kitty"], &["foot"]],
            repeat(&windows, 4)
                .chain([
                    Response::FocusedWindow(None),
                    focus_on(2),
                    windows.clone(),
                    focus_on(2),
                    windows.clone(),
                ])
                .collect(),
        );

        assert_eq!(reorder_steps(&client.sent), []);
    }

    #[test]
    fn reorder_refocuses_the_users_window() {
        let firefox = [test_tiled_window(12, 2, "firefox", 3)];
        let before = kitty_then_foot(&firefox);
        let client = reorder(
            &[&["foot"], &["kitty"]],
            repeat(&before, 4)
                .chain([
                    Response::FocusedWindow(Some(firefox[0].clone())),
                    focus_on(2),
                    before.clone(),
                    Response::Handled,
                    Response::Handled,
                    focus_on(2),
                    foot_then_kitty(&firefox),
                    focus_on(2),
                    Response::Handled,
                ])
                .collect(),
        );

        assert_eq!(
            reorder_steps(&client.sent),
            [Step::Focus(10), Step::Move(1), Step::Focus(12)]
        );
    }

    fn is_window_move(request: &Request) -> bool {
        matches!(
            request,
            Request::Action(Action::MoveWindowToWorkspace { .. })
        )
    }

    /// Whether `request` moves window `id` to workspace 2, leaving focus alone.
    fn is_unfocused_move_to_2(request: &Request, id: u64) -> bool {
        matches!(
            request,
            Request::Action(Action::MoveWindowToWorkspace {
                window_id: Some(w),
                reference: WorkspaceReferenceArg::Id(2),
                focus: false,
            }) if *w == id
        )
    }

    #[test]
    fn placement_moves_a_stray_window_without_focus() {
        let client = place(
            &spawned(&[&["foot"]], &[1]),
            &TEST_TIMING,
            vec![
                Response::Windows(vec![test_window(1, 1, "foot"), test_window(10, 1, "foot")]),
                Response::Handled,
                Response::Windows(vec![test_window(1, 1, "foot"), test_window(10, 2, "foot")]),
            ],
        );

        // The foot open before the spawn stays.
        assert_eq!(client.sent.len(), 3);
        assert!(
            is_unfocused_move_to_2(&client.sent[1], 10),
            "{:?}",
            client.sent
        );
    }

    /// The programs of `argvs` named as missing, when none is installed, after
    /// placement saw only `windows`.
    fn missing_after(argvs: &[&[&str]], windows: &[Window]) -> Vec<String> {
        let programs = spawned(argvs, &[1]);
        let listing = Response::Windows(windows.to_vec());
        let mut client = MockClient::new(repeat(&listing, 8).collect());
        let openings = place_windows_impl(&mut client, &programs, &WATCH_TIMING).unwrap();
        openings.missing(&programs.commands, |_| true)
    }

    #[test]
    fn placement_names_a_missing_program() {
        // Open before the spawn, or on another workspace: not the program's.
        let others = [test_window(1, 2, "foot"), test_window(12, 1, "firefox")];
        assert_eq!(missing_after(&[&["typo", "-x"]], &others), ["typo"]);
        // It may be what `typo` starts.
        assert!(missing_after(&[&["typo"]], &[test_window(12, 2, "firefox")]).is_empty());
        assert!(missing_after(&[&["foot"]], &[test_window(12, 2, "foot")]).is_empty());
    }

    #[test]
    fn placement_ignores_unmatched_new_windows() {
        let firefox = Response::Windows(vec![test_window(12, 1, "firefox")]);

        let client = place(
            &spawned(&[&["foot"]], &[]),
            &WATCH_TIMING,
            repeat(&firefox, 8).collect(),
        );

        assert!(!client.sent.iter().any(is_window_move));
    }

    #[test]
    fn placement_prefers_windows_already_on_the_workspace() {
        // The user opened foot 20 elsewhere while the program's foot 10 mapped in place.
        let client = place(
            &spawned(&[&["foot"]], &[]),
            &WATCH_TIMING,
            vec![Response::Windows(vec![
                test_window(20, 1, "foot"),
                test_window(10, 2, "foot"),
            ])],
        );

        assert_eq!(client.sent.len(), 1);
    }

    #[test]
    fn placement_moves_each_window_at_most_once() {
        let programs = spawned(&[&["foot"], &["kitty"]], &[]);
        let mut watch = Watch::new(&programs);
        let mut client = MockClient::new(vec![Response::Handled]);

        watch.claim_strays(&mut client, &[test_window(10, 2, "foot")]);
        watch.claim_strays(
            &mut client,
            &[test_window(10, 2, "foot"), test_window(11, 1, "kitty")],
        );
        // The user moved both on: foot from the workspace, kitty after it was moved there.
        watch.claim_strays(
            &mut client,
            &[test_window(10, 1, "foot"), test_window(11, 3, "kitty")],
        );

        assert_eq!(client.sent.len(), 1);
        assert!(is_unfocused_move_to_2(&client.sent[0], 11));
        assert!(watch.all_claimed);
    }

    #[test]
    fn placement_watches_for_a_slow_program_after_ordering() {
        let foot = Response::Windows(vec![test_tiled_window(10, 2, "foot", 1)]);

        let client = place(
            &spawned(&[&["foot"], &["kitty"]], &[]),
            &WATCH_TIMING,
            repeat(&foot, 6)
                .chain([
                    Response::FocusedWindow(None),
                    focus_on(2),
                    foot.clone(),
                    Response::Windows(vec![
                        test_tiled_window(10, 2, "foot", 1),
                        test_tiled_window(11, 1, "kitty", 1),
                    ]),
                    Response::Handled,
                ])
                .collect(),
        );

        assert!(is_unfocused_move_to_2(client.sent.last().unwrap(), 11));
        assert_eq!(reorder_steps(&client.sent), []);
    }

    #[test]
    fn move_window_to_existing_workspace_moves_directly() {
        let mut focused = test_workspace(2, Some("browser"), true);
        focused.active_window_id = Some(100);
        let mut client = MockClient::new(vec![
            Response::Workspaces(vec![
                test_workspace(1, Some("dyn-a My Project"), false),
                focused,
            ]),
            Response::Handled,
        ]);

        let created = move_window_impl(&mut client, "dyn-", 'a', "dyn-a", None, true).unwrap();

        assert!(!created);
        assert_eq!(client.sent.len(), 2);
        assert!(matches!(
            &client.sent[1],
            Request::Action(Action::MoveWindowToWorkspace {
                window_id: Some(100),
                reference: WorkspaceReferenceArg::Name(n),
                focus: true,
            }) if n == "dyn-a My Project"
        ));
    }

    #[test]
    fn move_window_creates_target_without_focus_change() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
        ]);

        let created = move_window_impl(&mut client, "dyn-", 'a', "dyn-a", None, true).unwrap();

        assert!(created);
        assert_eq!(client.sent.len(), 3);
        assert!(matches!(
            &client.sent[1],
            Request::Action(Action::SetWorkspaceName {
                name,
                workspace: Some(WorkspaceReferenceArg::Id(2)),
            }) if name == "dyn-a"
        ));
        assert!(matches!(
            &client.sent[2],
            Request::Action(Action::MoveWindowToWorkspace {
                window_id: Some(100),
                reference: WorkspaceReferenceArg::Id(2),
                focus: true,
            })
        ));
        // The old implementation focused the new workspace and back — no
        // FocusWorkspace action may appear at all.
        assert!(!client
            .sent
            .iter()
            .any(|r| matches!(r, Request::Action(Action::FocusWorkspace { .. }))));
    }

    #[test]
    fn move_window_without_focused_window_errors_before_naming() {
        let mut workspaces = workspaces_with_trailing_empty();
        workspaces[0].active_window_id = None;
        let mut client = MockClient::new(vec![Response::Workspaces(workspaces)]);

        let err = move_window_impl(&mut client, "dyn-", 'x', "dyn-x", None, true).unwrap_err();

        assert!(err.to_string().contains("no focused window"), "{err}");
        assert_eq!(client.sent.len(), 1);
    }

    #[test]
    fn move_window_moves_given_window() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces_with_trailing_empty()),
            Response::Handled,
            Response::Handled,
        ]);

        move_window_impl(&mut client, "dyn-", 'a', "dyn-a", Some(7), true).unwrap();

        assert_eq!(client.sent.len(), 3);
        assert!(matches!(
            &client.sent[2],
            Request::Action(Action::MoveWindowToWorkspace {
                window_id: Some(7),
                reference: WorkspaceReferenceArg::Id(2),
                focus: true,
            })
        ));
    }

    #[test]
    fn move_window_given_window_needs_no_focused_one() {
        let mut workspaces = workspaces_with_trailing_empty();
        workspaces[0].active_window_id = None;
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces),
            Response::Handled,
            Response::Handled,
        ]);

        move_window_impl(&mut client, "dyn-", 'a', "dyn-a", Some(7), true).unwrap();

        assert_eq!(client.sent.len(), 3);
    }

    #[test]
    fn move_window_no_follow_sends_focus_false() {
        for (workspaces, reference) in [
            (
                vec![
                    test_workspace(1, Some("dyn-a"), false),
                    workspaces_with_trailing_empty().remove(0),
                ],
                WorkspaceReferenceArg::Name("dyn-a".to_string()),
            ),
            (
                workspaces_with_trailing_empty(),
                WorkspaceReferenceArg::Id(2),
            ),
        ] {
            let mut client = MockClient::new(vec![
                Response::Workspaces(workspaces),
                Response::Handled,
                Response::Handled,
            ]);

            move_window_impl(&mut client, "dyn-", 'a', "dyn-a", None, false).unwrap();

            let last = client.sent.last().unwrap();
            assert!(
                matches!(
                    last,
                    Request::Action(Action::MoveWindowToWorkspace {
                        window_id: Some(100),
                        reference: r,
                        focus: false,
                    }) if *r == reference
                ),
                "{last:?}"
            );
        }
    }

    /// Focused workspace 1 on DP-1 and `dyn-a` (id 2) on `output`.
    fn dyn_a_on(output: &str) -> Vec<Workspace> {
        let mut dyn_a = test_workspace(2, Some("dyn-a Notes"), false);
        dyn_a.output = Some(output.to_string());
        vec![test_workspace(1, Some("browser"), true), dyn_a]
    }

    fn bring_here(workspaces: Vec<Workspace>, ch: char) -> Vec<Request> {
        let mut client = MockClient::new(vec![Response::Workspaces(workspaces), Response::Handled]);
        move_workspace_to_focused_output_impl(&mut client, "dyn-", ch).unwrap();
        client.sent
    }

    #[test]
    fn bring_here_moves_workspace_from_other_output() {
        let sent = bring_here(dyn_a_on("HDMI-A-1"), 'a');
        assert_eq!(sent.len(), 2);
        assert!(
            matches!(
                &sent[1],
                Request::Action(Action::MoveWorkspaceToMonitor {
                    output,
                    reference: Some(WorkspaceReferenceArg::Id(2)),
                }) if output == "DP-1"
            ),
            "{sent:?}"
        );
    }

    #[test]
    fn bring_here_noop_when_already_on_focused_output() {
        assert_eq!(bring_here(dyn_a_on("DP-1"), 'a').len(), 1);
    }

    #[test]
    fn bring_here_noop_when_missing() {
        assert_eq!(bring_here(dyn_a_on("HDMI-A-1"), 'b').len(), 1);
    }

    #[test]
    fn bring_here_noop_without_focused_workspace() {
        let mut workspaces = dyn_a_on("HDMI-A-1");
        workspaces[0].is_focused = false;
        assert_eq!(bring_here(workspaces, 'a').len(), 1);
    }

    #[test]
    fn workspace_id_by_name_ignores_ascii_case() {
        let mut client = MockClient::new(vec![Response::Workspaces(vec![
            test_workspace(4, Some("dyn-a"), false),
            test_workspace(5, Some("Mail"), false),
        ])]);

        assert_eq!(workspace_id_by_name_with(&mut client, "mail").unwrap(), 5);
    }

    #[test]
    fn workspace_id_by_name_errors_when_missing() {
        let mut client = MockClient::new(vec![Response::Workspaces(vec![test_workspace(
            1, None, true,
        )])]);

        let err = workspace_id_by_name_with(&mut client, "mail").unwrap_err();

        assert!(err.to_string().contains("'mail' not found"), "{err}");
        assert_eq!(client.sent.len(), 1);
    }

    #[test]
    fn focused_window_id_is_focused_workspaces_active_window() {
        assert_eq!(
            focused_window_id(&workspaces_with_trailing_empty()).unwrap(),
            100
        );

        let mut no_window = workspaces_with_trailing_empty();
        no_window[0].active_window_id = None;
        assert!(focused_window_id(&no_window).is_err());

        let mut unfocused = workspaces_with_trailing_empty();
        unfocused[0].is_focused = false;
        assert!(focused_window_id(&unfocused).is_err());
    }

    /// Retitle `target` among `workspaces`: the result and every request sent.
    fn retitle(
        workspaces: Vec<Workspace>,
        target: WorkspaceSelector,
        title: Option<&str>,
    ) -> (anyhow::Result<char>, Vec<Request>) {
        let mut client = MockClient::new(vec![
            Response::Workspaces(workspaces),
            Response::Handled,
            Response::Handled,
        ]);
        let result = retitle_workspace_impl(&mut client, "dyn-", target, title);
        (result, client.sent)
    }

    fn is_named_by_id(request: &Request, id: u64, name: &str) -> bool {
        matches!(
            request,
            Request::Action(Action::SetWorkspaceName {
                name: n,
                workspace: Some(WorkspaceReferenceArg::Id(i)),
            }) if n == name && *i == id
        )
    }

    #[test]
    fn retitle_key_sets_title_by_id() {
        let (result, sent) = retitle(
            vec![test_workspace(3, Some("dyn-a"), false)],
            WorkspaceSelector::Key('a'),
            Some("Notes"),
        );
        assert_eq!(result.unwrap(), 'a');
        assert_eq!(sent.len(), 2);
        assert!(is_named_by_id(&sent[1], 3, "dyn-a Notes"), "{sent:?}");
    }

    #[test]
    fn retitle_focused_clears_title() {
        let (result, sent) = retitle(
            vec![
                test_workspace(2, Some("dyn-a"), false),
                test_workspace(3, Some("dyn-b Notes"), true),
            ],
            WorkspaceSelector::Focused,
            None,
        );
        assert_eq!(result.unwrap(), 'b');
        assert_eq!(sent.len(), 2);
        assert!(is_named_by_id(&sent[1], 3, "dyn-b"), "{sent:?}");
    }

    #[test]
    fn retitle_trims_the_title() {
        for (title, expected) in [("  ", "dyn-a"), (" My title ", "dyn-a My title")] {
            let (result, sent) = retitle(
                vec![test_workspace(3, Some("dyn-a Notes"), false)],
                WorkspaceSelector::Key('a'),
                Some(title),
            );
            assert!(result.is_ok(), "{title:?}");
            assert!(is_named_by_id(&sent[1], 3, expected), "{title:?}: {sent:?}");
        }
    }

    #[test]
    fn retitle_unchanged_sends_nothing() {
        let (result, sent) = retitle(
            vec![test_workspace(3, Some("dyn-a Notes"), false)],
            WorkspaceSelector::Key('a'),
            Some("Notes"),
        );
        assert_eq!(result.unwrap(), 'a');
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn retitle_case_only_change_goes_through_bare_name() {
        let (result, sent) = retitle(
            vec![test_workspace(3, Some("dyn-a notes"), false)],
            WorkspaceSelector::Key('a'),
            Some("Notes"),
        );
        assert!(result.is_ok());
        assert_eq!(sent.len(), 3);
        assert!(is_named_by_id(&sent[1], 3, "dyn-a"), "{sent:?}");
        assert!(is_named_by_id(&sent[2], 3, "dyn-a Notes"), "{sent:?}");
    }

    #[test]
    fn retitle_refuses_name_held_by_other_workspace() {
        // Not dynamic (the prefix is case-sensitive), but niri still sees the name as taken.
        let (result, sent) = retitle(
            vec![
                test_workspace(3, Some("dyn-a"), false),
                test_workspace(4, Some("DYN-a notes"), false),
            ],
            WorkspaceSelector::Key('a'),
            Some("Notes"),
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("already named 'dyn-a Notes'"), "{err}");
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn retitle_case_only_change_refuses_taken_bare_name() {
        let (result, sent) = retitle(
            vec![
                test_workspace(3, Some("dyn-a notes"), false),
                test_workspace(4, Some("DYN-A"), false),
            ],
            WorkspaceSelector::Key('a'),
            Some("Notes"),
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("already named 'dyn-a'"), "{err}");
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn retitle_focused_non_dynamic_errors() {
        for (name, expected) in [(Some("01"), "'01' is not a dynamic"), (None, "no name")] {
            let (result, sent) = retitle(
                vec![test_workspace(1, name, true)],
                WorkspaceSelector::Focused,
                Some("x"),
            );
            let err = result.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            assert_eq!(sent.len(), 1);
        }
    }

    #[test]
    fn retitle_missing_key_errors() {
        let (result, sent) = retitle(
            vec![test_workspace(3, Some("dyn-b"), true)],
            WorkspaceSelector::Key('a'),
            Some("x"),
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("workspace 'dyn-a' does not exist"), "{err}");
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn retitle_without_focused_workspace_errors() {
        let (result, _) = retitle(
            vec![test_workspace(3, Some("dyn-b"), false)],
            WorkspaceSelector::Focused,
            None,
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no focused workspace"));
    }

    fn is_unset(request: &Request) -> bool {
        matches!(request, Request::Action(Action::UnsetWorkspaceName { .. }))
    }

    #[test]
    fn begin_delete_closes_only_that_workspaces_windows() {
        let mut client = MockClient::new(vec![
            Response::Workspaces(vec![test_workspace(10, Some("dyn-a My Project"), false)]),
            Response::Windows(vec![
                test_window(1, 10, "firefox"),
                test_window(2, 20, "kitty"),
                test_window(3, 10, "foot"),
            ]),
            Response::Handled,
            Response::Handled,
        ]);

        let pending = begin_delete_impl(&mut client, "dyn-", 'a').unwrap();

        assert_eq!(
            pending,
            PendingDelete {
                id: 10,
                name: "dyn-a My Project".to_string(),
                cwd: None,
            }
        );
        assert_eq!(client.sent.len(), 4);
        assert!(matches!(
            &client.sent[2],
            Request::Action(Action::CloseWindow { id: Some(1) })
        ));
        assert!(matches!(
            &client.sent[3],
            Request::Action(Action::CloseWindow { id: Some(3) })
        ));
    }

    #[test]
    fn begin_delete_missing_errors_without_actions() {
        let mut client = MockClient::new(vec![Response::Workspaces(vec![])]);

        let err = begin_delete_impl(&mut client, "dyn-", 'a').unwrap_err();

        assert!(err.to_string().contains("not found"));
        assert_eq!(client.sent.len(), 1);
    }

    fn pending_a() -> PendingDelete {
        PendingDelete {
            id: 10,
            name: "dyn-a".to_string(),
            cwd: None,
        }
    }

    #[test]
    fn finish_delete_waits_for_windows_then_unsets_by_id() {
        let mut client = MockClient::new(vec![
            Response::Windows(vec![
                test_window(1, 10, "firefox"),
                test_window(2, 20, "kitty"),
            ]),
            Response::Windows(vec![test_window(2, 20, "kitty")]),
            Response::Workspaces(vec![test_workspace(10, Some("dyn-a"), false)]),
            Response::Handled,
        ]);

        let unset = finish_delete_impl(
            &mut client,
            &pending_a(),
            Duration::ZERO,
            Duration::from_secs(60),
        )
        .unwrap();

        assert!(unset);
        assert_eq!(client.sent.len(), 4);
        assert!(matches!(
            &client.sent[3],
            Request::Action(Action::UnsetWorkspaceName {
                reference: Some(WorkspaceReferenceArg::Id(10)),
            })
        ));
    }

    #[test]
    fn finish_delete_keeps_name_when_windows_remain() {
        // A window that opened after the close request, such as a save prompt.
        let mut client = MockClient::new(vec![Response::Windows(vec![test_window(7, 10, "foot")])]);

        let err = finish_delete_impl(&mut client, &pending_a(), Duration::ZERO, Duration::ZERO)
            .unwrap_err();

        assert!(err.to_string().contains("did not close"), "{err}");
        assert_eq!(client.sent.len(), 1);
    }

    #[test]
    fn finish_delete_empty_workspace_unsets_at_once() {
        let mut client = MockClient::new(vec![
            Response::Windows(vec![]),
            Response::Workspaces(vec![test_workspace(10, Some("dyn-a"), false)]),
            Response::Handled,
        ]);

        let unset =
            finish_delete_impl(&mut client, &pending_a(), Duration::ZERO, Duration::ZERO).unwrap();

        assert!(unset);
        assert!(is_unset(&client.sent[2]));
    }

    #[test]
    fn finish_delete_leaves_a_workspace_that_lost_its_name() {
        let unnamed = test_workspace(10, None, false);
        let renamed = test_workspace(10, Some("dyn-a Notes"), false);
        // Cleanup removed it, and the user made a new dyn-a.
        let reused = test_workspace(11, Some("dyn-a"), false);
        for workspace in [unnamed, renamed, reused] {
            let mut client = MockClient::new(vec![
                Response::Windows(vec![]),
                Response::Workspaces(vec![workspace]),
            ]);

            let unset =
                finish_delete_impl(&mut client, &pending_a(), Duration::ZERO, Duration::ZERO)
                    .unwrap();

            assert!(!unset);
            assert!(!client.sent.iter().any(is_unset));
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    /// Clean up `dyn-` workspaces with `on_delete` hooks and no confirm delay.
    fn clean_up(client: MockClient, on_delete: &[&str]) -> MockClient {
        let config = cleanup::CleanupConfig {
            prefix: "dyn-".to_string(),
            on_delete: strings(on_delete),
        };
        let mut source = Cleanup(client);
        cleanup::pass(
            &mut source,
            &Spares::new(),
            &mut cleanup::Failures::default(),
            &config,
            Duration::ZERO,
        )
        .unwrap();
        source.0
    }

    #[test]
    fn cleanup_skips_focused_active_and_occupied() {
        let mut occupied = test_workspace(1, Some("dyn-a"), false);
        occupied.active_window_id = Some(100);
        let focused = test_workspace(2, Some("dyn-b"), true);
        let mut active = test_workspace(3, Some("dyn-c"), false);
        active.is_active = true;
        let empty = test_workspace(4, Some("dyn-d"), false);
        let non_dyn = test_workspace(5, Some("static"), false);

        let workspaces = vec![occupied, focused, active, empty, non_dyn];
        let windows = vec![test_window(100, 1, "firefox")];
        // Two listings, and one more right before the removal.
        let mut responses: Vec<Response> = (0..3)
            .flat_map(|_| {
                [
                    Response::Workspaces(workspaces.clone()),
                    Response::Windows(windows.clone()),
                ]
            })
            .collect();
        responses.push(Response::Handled);

        let client = clean_up(MockClient::new(responses), &[]);

        assert_eq!(client.sent.len(), 7);
        assert!(matches!(
            &client.sent[6],
            Request::Action(Action::UnsetWorkspaceName {
                reference: Some(WorkspaceReferenceArg::Name(n)),
            }) if n == "dyn-d"
        ));
    }

    #[test]
    fn cleanup_keeps_a_workspace_used_since_it_was_listed() {
        let empty = test_workspace(4, Some("dyn-d"), false);
        let focused = test_workspace(4, Some("dyn-d"), true);
        let window = test_window(100, 4, "firefox");
        for (workspace, windows) in [(focused, vec![]), (empty.clone(), vec![window])] {
            let client = MockClient::new(vec![
                Response::Workspaces(vec![empty.clone()]),
                Response::Windows(vec![]),
                Response::Workspaces(vec![empty.clone()]),
                Response::Windows(vec![]),
                Response::Workspaces(vec![workspace]),
                Response::Windows(windows),
            ]);

            let client = clean_up(client, &["h"]);

            assert_eq!(client.sent.len(), 6, "neither unset nor hooks");
        }
    }

    fn spawned_command(request: &Request) -> Option<&[String]> {
        match request {
            Request::Action(Action::Spawn { command }) => Some(command),
            _ => None,
        }
    }

    #[test]
    fn cleanup_runs_on_delete_hooks_after_each_unset() {
        let empty = vec![
            test_workspace(4, Some("dyn-d"), false),
            test_workspace(5, Some("dyn-e Notes"), false),
        ];
        let client = MockClient::new(vec![
            Response::Workspaces(empty.clone()),
            Response::Windows(vec![]),
            Response::Workspaces(empty.clone()),
            Response::Windows(vec![]),
            Response::Workspaces(empty.clone()),
            Response::Windows(vec![]),
            Response::Handled,
            Response::Handled,
            Response::Workspaces(empty),
            Response::Windows(vec![]),
            Response::Handled,
            Response::Handled,
        ]);

        let client = clean_up(client, &["h"]);

        assert_eq!(client.sent.len(), 12);
        for (unset, spawn, name, key) in [(6, 7, "dyn-d", "d"), (10, 11, "dyn-e Notes", "e")] {
            assert!(matches!(
                &client.sent[unset],
                Request::Action(Action::UnsetWorkspaceName {
                    reference: Some(WorkspaceReferenceArg::Name(n)),
                }) if n == name
            ));
            let command = spawned_command(&client.sent[spawn]).unwrap();
            assert!(command.contains(&format!("NDW_WORKSPACE_NAME={name}")));
            assert!(command.contains(&format!("NDW_WORKSPACE_KEY={key}")));
            assert_eq!(command.last().map(String::as_str), Some("h"));
        }
    }

    #[test]
    fn match_windows_finds_wrapped_programs() {
        let windows = vec![
            test_window(14, 2, "Alacritty"),
            test_window(13, 2, "org.mozilla.firefox"),
            test_window(12, 2, "foot"),
            test_window(11, 2, "kitty"),
            test_window(10, 2, "com.slack.Slack"),
        ];

        let slots = match_windows(
            &commands(&[
                &["flatpak", "run", "com.slack.Slack"],
                &["uwsm", "app", "--", "kitty"],
                &["env", "FOO=1", "foot"],
                &["app2unit", "firefox"],
                &["sh", "-c", "sleep 1; exec alacritty"],
            ]),
            &windows,
        );

        assert_eq!(slots, [Some(10), Some(11), Some(12), Some(13), Some(14)]);
    }

    #[test]
    fn match_windows_prefers_executable_matches() {
        let windows = vec![test_window(10, 2, "kitty"), test_window(11, 2, "kitty")];

        let slots = match_windows(
            &commands(&[&["uwsm", "app", "--", "kitty"], &["kitty"]]),
            &windows,
        );

        assert_eq!(slots, [Some(11), Some(10)]);
    }

    #[test]
    fn match_windows_ignores_empty_basenames_and_missing_app_ids() {
        let mut no_app_id = test_window(10, 2, "");
        no_app_id.app_id = None;
        let windows = vec![no_app_id, test_window(11, 2, "")];

        let slots = match_windows(&commands(&[&["code", "/home/me/dev/"]]), &windows);

        assert_eq!(slots, [None]);
    }

    #[test]
    fn match_windows_leaves_renamed_binaries_unmatched() {
        // A known limit: the executable shares no word with the app id.
        let windows = vec![test_window(10, 2, "org.gnome.TextEditor")];

        let slots = match_windows(&commands(&[&["gnome-text-editor"]]), &windows);

        assert_eq!(slots, [None]);
    }

    #[test]
    fn new_workspace_windows_filters_correctly() {
        let windows = vec![
            test_window(1, 10, "firefox"),
            test_window(2, 10, "kitty"),
            test_window(3, 20, "slack"),
            test_window(4, 10, "code"),
        ];

        let result: Vec<u64> = new_workspace_windows(&windows, 10).map(|w| w.id).collect();

        assert_eq!(result, vec![1, 2, 4]);
    }

    #[test]
    fn new_workspace_windows_empty() {
        let windows = vec![test_window(1, 20, "firefox"), test_window(2, 30, "kitty")];

        let result: Vec<u64> = new_workspace_windows(&windows, 10).map(|w| w.id).collect();

        assert!(result.is_empty());
    }

    #[test]
    fn find_workspace_by_char_basic() {
        let workspaces = vec![
            test_workspace(1, Some("dyn-a"), false),
            test_workspace(2, Some("dyn-b My Project"), true),
            test_workspace(3, None, false),
        ];

        // Bare name
        let ws = find_workspace_by_char(&workspaces, "dyn-", 'a');
        assert_eq!(ws.map(|w| w.id), Some(1));

        // Titled name
        let ws = find_workspace_by_char(&workspaces, "dyn-", 'b');
        assert_eq!(ws.map(|w| w.id), Some(2));

        // Not found
        let ws = find_workspace_by_char(&workspaces, "dyn-", 'z');
        assert!(ws.is_none());

        // None-named workspaces never match
        let ws = find_workspace_by_char(&workspaces, "dyn-", 'c');
        assert!(ws.is_none());
    }

    #[test]
    fn find_workspace_by_char_ignores_lookalike_names() {
        let workspaces = vec![test_workspace(1, Some("dyn-alpha"), false)];
        assert!(find_workspace_by_char(&workspaces, "dyn-", 'a').is_none());
    }

    #[test]
    fn only_events_that_can_empty_a_workspace_prompt_cleanup() {
        let cleanup = Cleanup(MockClient::new(vec![]));
        let prompts = |event: &Event| {
            let line = serde_json::to_vec(event).unwrap();
            cleanup::Source::may_empty_a_workspace(&cleanup, &line)
        };
        assert!(prompts(&Event::WindowClosed { id: 1 }));
        assert!(!prompts(&Event::WindowFocusChanged { id: None }));
        // From a newer niri.
        assert!(!cleanup::Source::may_empty_a_workspace(
            &cleanup,
            b"{\"NotAnEvent\":{}}\n"
        ));
    }
}
