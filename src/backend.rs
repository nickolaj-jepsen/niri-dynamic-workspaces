//! The compositor seam: what the overlay and CLI need from a compositor, as
//! the [`Backend`] trait, plus the models both implementations share.
//!
//! [`select`] picks the implementation once per process and [`current`]
//! hands it out; Niri is the default.
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, OnceLock};

use anyhow::{bail, Context};

use crate::cleanup::{self, CleanupConfig, Spares};
use crate::config;
use crate::state;
use crate::{niri, programs, umbriel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceSelector {
    /// The dynamic workspace with this key.
    Key(char),
    /// The focused workspace, which must be dynamic.
    Focused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayEvent {
    /// Focus may have moved (workspace activation or window focus change).
    FocusChanged,
    /// Workspaces or windows changed; overlay cards may be stale.
    Structural,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Choice {
    #[default]
    Auto,
    Niri,
    Umbriel,
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: u64,
    pub idx: u8,
    pub name: Option<String>,
    pub output: Option<String>,
    pub is_focused: bool,
    pub is_active: bool,
    pub is_urgent: bool,
    pub active_window_id: Option<u64>,
}

impl From<niri_ipc::Workspace> for Workspace {
    fn from(ws: niri_ipc::Workspace) -> Self {
        Self {
            id: ws.id,
            idx: ws.idx,
            name: ws.name,
            output: ws.output,
            is_focused: ws.is_focused,
            is_active: ws.is_active,
            is_urgent: ws.is_urgent,
            active_window_id: ws.active_window_id,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Window {
    pub id: u64,
    /// `None` when the window has not set one.
    pub app_id: Option<String>,
    pub workspace_id: Option<u64>,
    pub is_urgent: bool,
}

impl From<niri_ipc::Window> for Window {
    fn from(w: niri_ipc::Window) -> Self {
        Self {
            id: w.id,
            app_id: w.app_id.filter(|id| !id.is_empty()),
            workspace_id: w.workspace_id,
            is_urgent: w.is_urgent,
        }
    }
}

/// A named group of windows the compositor shows over any workspace, and
/// hides again, together.
#[derive(Clone, Debug)]
pub struct Scratchpad {
    pub name: String,
    pub window_count: usize,
    pub is_visible: bool,
    pub is_urgent: bool,
}

/// The dynamic workspace [`Backend::switch_workspace`] focuses or creates.
#[derive(Clone, Copy, Debug)]
pub struct Create<'a> {
    pub prefix: &'a str,
    pub ch: char,
    /// Full name, title included.
    pub ws_name: &'a str,
    /// Argument vectors to spawn on a new workspace; empty ones are skipped.
    pub commands: &'a [Vec<String>],
    /// The local working directory to record for a new workspace.
    pub cwd: Option<&'a str>,
}

/// Blocking work; returns the programs that opened no window because they are
/// not installed.
pub type Background = Box<dyn FnOnce() -> Vec<String> + Send>;

pub struct Switched {
    /// Whether the workspace was created rather than merely focused.
    pub created: bool,
    /// Work left over, to run off the main thread while the application is
    /// held: watching for the new programs' windows and arranging them.
    pub background: Option<Background>,
}

/// A workspace whose windows were asked to close, for
/// [`Backend::finish_delete`].
#[derive(Debug, PartialEq, Eq)]
pub struct PendingDelete {
    pub id: u64,
    /// Full name at lookup, title included.
    pub name: String,
    /// The directory recorded for it, which deleting forgets.
    pub cwd: Option<PathBuf>,
}

/// One compositor, as the overlay and CLI use it. Workspace and window ids
/// are opaque handles: only the backend that issued one can interpret it.
pub trait Backend: Sync {
    fn list_workspaces(&self) -> anyhow::Result<Vec<Workspace>>;
    fn list_windows(&self) -> anyhow::Result<Vec<Window>>;
    /// Whether the compositor treats `a` and `b` as the same workspace name.
    fn same_workspace_name(&self, a: &str, b: &str) -> bool;
    fn workspace_id_by_name(&self, name: &str) -> anyhow::Result<u64>;
    fn focus_workspace_by_id(&self, id: u64) -> anyhow::Result<()>;
    /// Move `window` (`None`: the focused one) to workspace `id`.
    fn move_window_to_workspace_by_id(
        &self,
        id: u64,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<()>;
    fn dynamic_workspace_exists(&self, prefix: &str, ch: char) -> anyhow::Result<bool>;
    /// Move the dynamic workspace for `ch` onto the focused output, unless
    /// it is already there or does not exist.
    fn move_workspace_to_focused_output(&self, prefix: &str, ch: char) -> anyhow::Result<()>;
    /// Set or clear a dynamic workspace's title; returns its key.
    fn retitle_workspace(
        &self,
        prefix: &str,
        target: WorkspaceSelector,
        title: Option<&str>,
    ) -> anyhow::Result<char>;
    /// The directory recorded for the dynamic workspace `name` with key `ch`,
    /// which may not exist (any more).
    fn recorded_cwd(&self, prefix: &str, ch: char, name: &str) -> anyhow::Result<Option<PathBuf>>;
    /// Focus the workspace, creating it and spawning its programs when it
    /// does not exist yet.
    fn switch_workspace(&self, create: &Create<'_>) -> anyhow::Result<Switched>;
    /// Move `window` (`None`: the focused one) to the dynamic workspace for
    /// `ch`, creating it if needed; returns whether it was created.
    fn move_window(
        &self,
        prefix: &str,
        ch: char,
        ws_name: &str,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<bool>;
    /// The compositor's scratchpads; none where it has no such thing.
    fn list_scratchpads(&self) -> anyhow::Result<Vec<Scratchpad>>;
    /// Fail when there is no such scratchpad.
    fn check_scratchpad(&self, name: &str) -> anyhow::Result<()>;
    /// Show the scratchpad on the current output, or hide it when it is there.
    fn toggle_scratchpad(&self, name: &str) -> anyhow::Result<()>;
    /// Move `window` (`None`: the focused one) into the scratchpad.
    fn move_window_to_scratchpad(&self, name: &str, window: Option<u64>) -> anyhow::Result<()>;
    /// Ask every window on the workspace for `ch` to close.
    fn begin_delete(&self, prefix: &str, ch: char) -> anyhow::Result<PendingDelete>;
    /// Wait for the pending workspace's windows to close, then remove it.
    /// Returns whether it did: `false` when something else removed it first.
    fn finish_delete(
        &self,
        prefix: &str,
        ch: char,
        pending: &PendingDelete,
    ) -> anyhow::Result<bool>;
    /// The workspaces the daemon's cleanup must leave alone.
    fn spares(&self) -> &Spares;
    /// Forward overlay-relevant events to `on_event` while `alive` is true.
    fn run_overlay_event_stream(&self, alive: &AtomicBool, on_event: &mut dyn FnMut(OverlayEvent));
    /// Launch `argv` through the compositor, in its environment.
    fn spawn(&self, argv: &[String]) -> anyhow::Result<()>;
    /// Run `hooks` in the background with `env` set; a failure only warns.
    fn run_hooks(&self, hooks: &[String], env: &[(String, String)]) {
        programs::run_hooks(hooks, env, |argv| self.spawn(argv));
    }
    /// Run the daemon's [`cleanup`] of empty workspaces for the life of the
    /// process.
    fn run_cleanup(&self, config: &mut dyn FnMut() -> Option<CleanupConfig>);
}

static UMBRIEL: OnceLock<umbriel::Client> = OnceLock::new();

/// Resolve against the invoking environment, before GTK can forward commands.
/// Only Umbriel needs a per-socket application ID; keep Niri's existing ID.
pub fn select(choice: Choice, app_id: &mut String) -> anyhow::Result<()> {
    if choice == Choice::Niri {
        return Ok(());
    }
    let client = umbriel::Client::from_env();
    if choice == Choice::Auto {
        let umbriel = client.as_ref().is_some_and(umbriel::Client::is_running);
        if !umbriel {
            return Ok(()); // Keep Niri's diagnostics when its socket is missing.
        }
        if niri::list_workspaces().is_ok() {
            bail!("both Niri and Umbriel IPC are reachable; select --compositor explicitly");
        }
    }
    let client = client.context("set UMBRIEL_SOCKET or run inside an Umbriel session")?;
    let mut hash = DefaultHasher::new();
    client.socket().hash(&mut hash);
    let _ = write!(app_id, ".Umbriel{:x}", hash.finish());
    if let Err(e) = client.start_session() {
        eprintln!("warning: {e:#}");
    }
    assert!(UMBRIEL.set(client).is_ok(), "compositor already selected");
    Ok(())
}

/// The selected compositor; Niri until [`select`] chooses another.
pub fn current() -> &'static dyn Backend {
    match UMBRIEL.get() {
        Some(client) => client,
        None => &Niri,
    }
}

/// The local working directory recorded for a dynamic workspace: the one with
/// key `ch`, or the focused one without it. `None` when it has none or that
/// is gone, and an error when there is no such workspace or it is not dynamic.
pub fn workspace_cwd(prefix: &str, ch: Option<char>) -> anyhow::Result<Option<PathBuf>> {
    let backend = current();
    let name = backend
        .list_workspaces()?
        .into_iter()
        .find(|ws| match ch {
            Some(ch) => ws.name.as_deref().is_some_and(|name| {
                config::parse_dynamic_name(name, prefix).is_some_and(|(key, _)| key == ch)
            }),
            None => ws.is_focused,
        })
        .with_context(|| match ch {
            Some(ch) => format!("workspace '{prefix}{ch}' not found"),
            None => "no focused workspace".to_string(),
        })?
        .name
        .with_context(|| match ch {
            Some(ch) => format!("workspace '{prefix}{ch}' is not a dynamic workspace"),
            None => "the focused workspace is not a dynamic workspace".to_string(),
        })?;
    let Some((ch, _)) = config::parse_dynamic_name(&name, prefix) else {
        bail!("workspace '{name}' is not a dynamic workspace");
    };
    let cwd = backend.recorded_cwd(prefix, ch, &name)?;
    Ok(cwd.filter(|cwd| cwd.is_dir()))
}

/// Niri: the IPC lives in [`niri`], and [`state`] keeps what niri cannot.
struct Niri;

impl Backend for Niri {
    fn list_workspaces(&self) -> anyhow::Result<Vec<Workspace>> {
        Ok(niri::list_workspaces()?
            .into_iter()
            .map(Workspace::from)
            .collect())
    }

    fn list_windows(&self) -> anyhow::Result<Vec<Window>> {
        Ok(niri::list_windows()?
            .into_iter()
            .map(Window::from)
            .collect())
    }

    fn same_workspace_name(&self, a: &str, b: &str) -> bool {
        niri::same_workspace_name(a, b)
    }

    fn workspace_id_by_name(&self, name: &str) -> anyhow::Result<u64> {
        niri::workspace_id_by_name(name)
    }

    fn focus_workspace_by_id(&self, id: u64) -> anyhow::Result<()> {
        niri::focus_workspace_by_id(id)
    }

    fn move_window_to_workspace_by_id(
        &self,
        id: u64,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<()> {
        niri::move_window_to_workspace_by_id(id, window, follow)
    }

    fn dynamic_workspace_exists(&self, prefix: &str, ch: char) -> anyhow::Result<bool> {
        niri::dynamic_workspace_exists(prefix, ch)
    }

    fn move_workspace_to_focused_output(&self, prefix: &str, ch: char) -> anyhow::Result<()> {
        niri::move_workspace_to_focused_output(prefix, ch)
    }

    fn retitle_workspace(
        &self,
        prefix: &str,
        target: WorkspaceSelector,
        title: Option<&str>,
    ) -> anyhow::Result<char> {
        niri::retitle_workspace(prefix, target, title)
    }

    fn recorded_cwd(&self, _prefix: &str, ch: char, name: &str) -> anyhow::Result<Option<PathBuf>> {
        Ok(state::lookup(ch, name))
    }

    fn switch_workspace(&self, create: &Create<'_>) -> anyhow::Result<Switched> {
        let (created, placement) =
            niri::switch_workspace(create.prefix, create.ch, create.ws_name, create.commands)?;
        if let Some(id) = created {
            // It stays empty until a program maps a window, which the daemon's
            // cleanup would take for abandoned once the user switches away.
            if create.commands.iter().any(|command| !command.is_empty()) {
                niri::SPARES.spare_starting(id);
            }
            if let Err(e) = state::remember(create.ch, create.ws_name, create.cwd) {
                eprintln!("warning: {e:#}");
            }
        }
        Ok(Switched {
            created: created.is_some(),
            background: placement.map(|programs| {
                Box::new(move || niri::place_spawned_windows(&programs)) as Background
            }),
        })
    }

    fn move_window(
        &self,
        prefix: &str,
        ch: char,
        ws_name: &str,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<bool> {
        let created = niri::move_window_to_workspace(prefix, ch, ws_name, window, follow)?;
        if created {
            // The moved window is the workspace's content: no template, so no directory.
            if let Err(e) = state::remember(ch, ws_name, None) {
                eprintln!("warning: {e:#}");
            }
        }
        Ok(created)
    }

    fn list_scratchpads(&self) -> anyhow::Result<Vec<Scratchpad>> {
        Ok(Vec::new())
    }

    fn check_scratchpad(&self, name: &str) -> anyhow::Result<()> {
        bail!("cannot toggle scratchpad '{name}': niri has no scratchpads")
    }

    fn toggle_scratchpad(&self, name: &str) -> anyhow::Result<()> {
        self.check_scratchpad(name)
    }

    fn move_window_to_scratchpad(&self, name: &str, _window: Option<u64>) -> anyhow::Result<()> {
        bail!("cannot move a window to scratchpad '{name}': niri has no scratchpads")
    }

    fn begin_delete(&self, prefix: &str, ch: char) -> anyhow::Result<PendingDelete> {
        let mut pending = niri::begin_delete(prefix, ch)?;
        pending.cwd = state::lookup(ch, &pending.name);
        Ok(pending)
    }

    fn finish_delete(
        &self,
        _prefix: &str,
        ch: char,
        pending: &PendingDelete,
    ) -> anyhow::Result<bool> {
        let deleted = niri::finish_delete(pending)?;
        if deleted {
            // Before the hooks, so a workspace recreated meanwhile starts clean.
            state::forget(ch, &pending.name);
        }
        Ok(deleted)
    }

    fn spares(&self) -> &Spares {
        &niri::SPARES
    }

    fn run_overlay_event_stream(&self, alive: &AtomicBool, on_event: &mut dyn FnMut(OverlayEvent)) {
        niri::run_overlay_event_stream(alive, on_event);
    }

    fn spawn(&self, argv: &[String]) -> anyhow::Result<()> {
        niri::spawn(argv)
    }

    fn run_cleanup(&self, config: &mut dyn FnMut() -> Option<CleanupConfig>) {
        cleanup::run(
            &mut niri::Cleanup(niri::SocketClient),
            &niri::SPARES,
            config,
        );
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::{Window, Workspace};

    pub fn test_workspace(id: u64, name: Option<&str>, focused: bool) -> Workspace {
        crate::test_helpers::test_workspace(id, name, focused).into()
    }

    pub fn test_window(id: u64, workspace_id: u64, app_id: &str) -> Window {
        crate::test_helpers::test_window(id, workspace_id, app_id).into()
    }
}
