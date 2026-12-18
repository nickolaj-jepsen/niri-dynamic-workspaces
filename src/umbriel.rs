//! Experimental Umbriel adapter. Native names are declared in an include this
//! app owns; changing a declaration's name would replace the workspace, not
//! rename it. The include is stamped with the compositor run that wrote it, so
//! rules left over by an earlier run are dropped instead of trusted.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::{
    Backend, Background, Create, OverlayEvent, PendingDelete, Scratchpad, Switched, Window,
    Workspace, WorkspaceSelector,
};
use crate::cleanup::{self, wait_until_closed, CleanupConfig, Removable, Spares, CLOSE_TIMEOUT};
use crate::config::{expand_tilde, parse_dynamic_name, workspace_name, workspace_name_with_title};
use crate::events::{self, Stream};
use crate::programs::{self, match_apps, Openings};

const IPC_TIMEOUT: Duration = Duration::from_secs(2);
const HEADER: &str = "# niri-dynamic-workspaces: ";

/// How long the client waits for the compositor to act.
#[derive(Clone, Copy)]
struct Timing {
    /// For a config reload or an action to show its effect.
    settle: Duration,
    /// For the windows of a workspace being deleted to close.
    close: Duration,
    poll: Duration,
    /// For the windows of a new workspace's programs to open.
    open: Duration,
    /// How long those windows stay the same before their columns are ordered.
    stable: Duration,
}

const TIMING: Timing = Timing {
    settle: Duration::from_secs(2),
    close: CLOSE_TIMEOUT,
    poll: Duration::from_millis(50),
    open: Duration::from_secs(15),
    stable: Duration::from_millis(500),
};

/// Umbriel's JSON IPC: a request line answered by `{"ok": …}` or `{"err": …}`.
pub trait Transport: Send + Sync {
    /// Send `request` and return the reply's `ok` value.
    fn request(&self, request: &Value) -> anyhow::Result<Value>;

    /// Identifies this run of the compositor; a restarted one differs.
    fn session(&self) -> anyhow::Result<String>;

    /// Subscribe to `events`, one JSON line each. A read that sees no event
    /// for `timeout` fails with a timeout error and can be retried.
    fn subscribe(&self, events: &[&str], timeout: Duration) -> anyhow::Result<Box<dyn BufRead>>;
}

/// The compositor's socket, one connection per request.
struct SocketTransport {
    socket: PathBuf,
}

impl SocketTransport {
    fn connect(&self, request: &Value) -> anyhow::Result<BufReader<UnixStream>> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect to Umbriel ({})", self.socket.display()))?;
        stream.set_write_timeout(Some(IPC_TIMEOUT))?;
        stream.set_read_timeout(Some(IPC_TIMEOUT))?;
        serde_json::to_writer(&mut stream, request)?;
        stream.write_all(b"\n")?;
        Ok(BufReader::new(stream))
    }
}

impl Transport for SocketTransport {
    fn request(&self, request: &Value) -> anyhow::Result<Value> {
        let mut line = String::new();
        self.connect(request)?.read_line(&mut line)?;
        let mut reply: Value = serde_json::from_str(&line).context("invalid Umbriel IPC reply")?;
        if let Some(message) = reply.get("err") {
            bail!("Umbriel: {}", message.as_str().unwrap_or("unknown error"));
        }
        Ok(reply
            .get_mut("ok")
            .context("missing Umbriel IPC result")?
            .take())
    }

    /// The socket file is made anew by every compositor run, even at the
    /// same path, so its inode and mtime tell the runs apart.
    fn session(&self) -> anyhow::Result<String> {
        let socket = fs::metadata(&self.socket)
            .with_context(|| format!("inspect Umbriel socket {}", self.socket.display()))?;
        Ok(format!(
            "{}:{}.{}",
            socket.ino(),
            socket.mtime(),
            socket.mtime_nsec()
        ))
    }

    fn subscribe(&self, events: &[&str], timeout: Duration) -> anyhow::Result<Box<dyn BufRead>> {
        let reader = self.connect(&json!({"cmd":"subscribe", "events":events}))?;
        reader.get_ref().set_read_timeout(Some(timeout))?;
        Ok(Box::new(reader))
    }
}

pub struct Client {
    transport: Arc<dyn Transport>,
    socket: PathBuf,
    include: Option<PathBuf>,
    ids: Mutex<Ids>,
    /// Keyed by [`Client::handle`].
    spares: Spares,
    timing: Timing,
}

/// UI references are copyable handles; the native string (not its position or
/// hash) is the identity. Use separate keys for windows and workspaces.
#[derive(Default)]
struct Ids(indexmap::IndexSet<(bool, String)>);

impl Ids {
    fn id(&mut self, is_window: bool, id: &str) -> u64 {
        self.0.insert_full((is_window, id.to_owned())).0 as u64
    }

    fn matches(&self, id: u64, is_window: bool, native: &str) -> bool {
        self.0
            .get_index(id as usize)
            .is_some_and(|(w, n)| *w == is_window && n == native)
    }
}

#[derive(Clone, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent Umbriel IPC flags"
)]
struct NativeWorkspace {
    id: String,
    name: String,
    named: bool,
    index: u8,
    output: String,
    focused: bool,
    active: bool,
    urgent: bool,
    focused_window: String,
    window_count: usize,
    /// Kept while empty and inactive, as one with a rule is.
    persistent: bool,
    /// The last active workspace of its output before the current one.
    previous: bool,
    layout: String,
}

impl NativeWorkspace {
    /// Whether only a launch that has opened no window yet holds this retired
    /// workspace: Umbriel removes it when the launch expires, about 30 s in.
    fn lingers(&self) -> bool {
        self.named && !self.persistent && !self.active && self.window_count == 0
    }
}

#[derive(Deserialize)]
struct NativeWindow {
    id: String,
    app_id: String,
    workspace: String,
    pinned: bool,
    /// From 0; negative for a floating window or outside a scrolling layout.
    column: i32,
    /// The scratchpad holding it; empty for a window on a workspace.
    scratchpad: String,
    visible: bool,
    urgent: bool,
}

/// Puts the columns of a new workspace's programs in command order, which
/// Umbriel leaves in the order their windows opened, and finds the programs
/// that are not installed.
struct ColumnOrder {
    transport: Arc<dyn Transport>,
    /// The native id of the workspace.
    workspace: String,
    /// Non-empty argument vectors, in the desired column order.
    commands: Vec<Vec<String>>,
    timing: Timing,
}

impl ColumnOrder {
    /// Order the columns each time the workspace's windows settle, until there
    /// is one per program or their time to open is up; returns the programs
    /// that opened none because they are not installed. Best effort: the
    /// overlay is closed by now, so problems go to stderr.
    fn run(&self) -> Vec<String> {
        match self.watch() {
            Ok(openings) => openings.missing(&self.commands, programs::is_missing),
            Err(e) => {
                eprintln!("warning: failed to order program windows: {e:#}");
                Vec::new()
            }
        }
    }

    fn watch(&self) -> anyhow::Result<Openings<String>> {
        let deadline = Instant::now() + self.timing.open;
        let mut seen = HashSet::new();
        let mut changed = Some(Instant::now());
        let mut openings = Openings::new();
        while Instant::now() < deadline {
            let windows = self.windows()?;
            let apps = windows.iter().map(|w| (w.id.clone(), w.app_id.as_str()));
            let slots = match_apps(&self.commands, apps);
            openings.note(windows.iter().map(|w| w.id.clone()), &slots);
            let ids: HashSet<String> = windows.iter().map(|w| w.id.clone()).collect();
            if ids != seen {
                seen = ids;
                changed = Some(Instant::now());
            } else if changed.is_some_and(|at| at.elapsed() >= self.timing.stable) {
                changed = None;
                if self.commands.len() >= 2 {
                    self.arrange(&windows)?;
                }
                if windows.len() >= self.commands.len() {
                    break;
                }
            }
            thread::sleep(self.timing.poll);
        }
        Ok(openings)
    }

    fn windows(&self) -> anyhow::Result<Vec<NativeWindow>> {
        let mut windows: Vec<NativeWindow> = query(&*self.transport, &json!({"cmd":"windows"}))?;
        windows.retain(|w| !w.pinned && w.workspace == self.workspace);
        // Umbriel lists the last focused one first; programs that share an app
        // id are told apart by the columns they opened in. Floating ones last.
        windows.sort_by_key(|w| (w.column < 0, w.column));
        Ok(windows)
    }

    /// The workspace while its columns can be ordered: Umbriel only moves the
    /// focused column, and focusing one would pull a user who left back.
    fn orderable(&self) -> anyhow::Result<Option<NativeWorkspace>> {
        Ok(attached_workspaces(&*self.transport)?
            .into_iter()
            .find(|w| w.id == self.workspace && w.focused && w.layout == "scrolling"))
    }

    /// Move the column of each program's window among `windows` to its place,
    /// then give the focus back.
    fn arrange(&self, windows: &[NativeWindow]) -> anyhow::Result<()> {
        let apps = windows.iter().map(|w| (w.id.as_str(), w.app_id.as_str()));
        let mut restore = None;
        for (place, id) in (0..).zip(match_apps(&self.commands, apps)) {
            let Some(id) = id else { continue };
            let Some(workspace) = self.orderable()? else {
                return Ok(());
            };
            // Earlier moves shift columns, so read the current ones.
            let current = self.windows()?;
            let last = current.iter().map(|w| w.column).max().unwrap_or_default();
            let Some(from) = current
                .iter()
                .find(|w| w.id == id && w.column >= 0)
                .map(|w| w.column)
            else {
                continue;
            };
            let to = last.min(place);
            if from == to {
                continue;
            }
            restore.get_or_insert(workspace.focused_window);
            focus_window(&*self.transport, id)?;
            let step = if from < to {
                "column-move-right"
            } else {
                "column-move-left"
            };
            for _ in 0..from.abs_diff(to) {
                self.transport
                    .request(&json!({"cmd":"action", "action":step}))?;
            }
        }
        match restore {
            Some(id) if !id.is_empty() && self.orderable()?.is_some() => {
                focus_window(&*self.transport, &id)
            }
            _ => Ok(()),
        }
    }
}

/// Focus `window`, and show its workspace. While an overlay holds the
/// keyboard this still makes it the one Umbriel's window actions pick.
fn focus_window(transport: &dyn Transport, window: &str) -> anyhow::Result<()> {
    transport
        .request(&json!({"cmd":"action", "action":"window-focus", "window":window}))
        .map(drop)
}

/// The `sh` command line that runs `argv` as niri would: only a `~/` that
/// starts the program is expanded. Every argument is quoted, as which bare
/// characters are special depends on the shell (`{a,b}` is in bash).
fn shell_command(argv: &[String]) -> String {
    let mut command = "exec".to_owned();
    for (i, arg) in argv.iter().enumerate() {
        let arg = if i == 0 {
            expand_tilde(arg)
        } else {
            arg.clone()
        };
        command.push_str(" '");
        command.push_str(&arg.replace('\'', r"'\''"));
        command.push('\'');
    }
    command
}

fn query<T: DeserializeOwned>(transport: &dyn Transport, request: &Value) -> anyhow::Result<T> {
    serde_json::from_value(transport.request(request)?).context("unexpected Umbriel IPC result")
}

/// The workspaces on an output. One that no output has room for, as when none
/// is connected, has neither output nor index, and no action can show it.
fn attached_workspaces(transport: &dyn Transport) -> anyhow::Result<Vec<NativeWorkspace>> {
    let mut listed: Vec<Value> = query(transport, &json!({"cmd":"workspaces"}))?;
    listed.retain(|ws| !ws["output"].is_null());
    serde_json::from_value(Value::Array(listed)).context("unexpected Umbriel IPC result")
}

#[derive(Clone, Deserialize, Serialize)]
struct Rule {
    name: String,
    home_output: String,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Managed {
    output: String,
    title: Option<String>,
    /// Local working directory for the workspace's processes, which `cwd`
    /// reports back. Left out when unset, so an include written by a version
    /// without it still loads and rewrites identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
}

type Rules = BTreeMap<String, Managed>;

#[derive(Serialize)]
struct Include {
    workspace: Vec<Rule>,
}

/// The header line's payload: the rules, and the compositor run they are for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    session: String,
    workspaces: Rules,
}

/// Where the include lives unless `NDW_UMBRIEL_INCLUDE` names another file.
fn default_include(runtime_dir: &Path) -> PathBuf {
    runtime_dir
        .join("niri-dynamic-workspaces")
        .join("umbriel.toml")
}

fn render(session: &str, rules: &Rules) -> anyhow::Result<String> {
    let workspace = rules
        .iter()
        .map(|(name, entry)| Rule {
            name: name.clone(),
            home_output: entry.output.clone(),
        })
        .collect();
    let header = format!(
        "{HEADER}{}\n",
        json!({"session": session, "workspaces": rules})
    );
    let include = Include { workspace };
    // An explicit `workspace = []` would wipe rules from earlier includes.
    if include.workspace.is_empty() {
        Ok(header)
    } else {
        Ok(header + &toml::to_string(&include)?)
    }
}

/// The rules an app-owned include declares and the compositor run they are
/// for. Only its header line is read: every write regenerates the body from
/// it, so a body that was edited, or written by a version that renders it
/// differently, repairs itself.
///
/// The run is `None` for an empty file, and for a header from before runs
/// were recorded, whose file was always made fresh for its session.
fn parse_include(data: &str) -> anyhow::Result<(Option<String>, Rules)> {
    if data.trim().is_empty() {
        return Ok((None, Rules::new()));
    }
    let header = data
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(HEADER))
        .context("not a workspace file of this app; it is left untouched")?;
    if let Ok(header) = serde_json::from_str::<Header>(header) {
        return Ok((Some(header.session), header.workspaces));
    }
    let rules = serde_json::from_str(header)
        .context("damaged header line; empty the file to start over")?;
    Ok((None, rules))
}

/// The include's content; a file that is not there yet reads as empty.
fn read_include(path: &Path) -> anyhow::Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        other => other.with_context(|| format!("read {}", path.display())),
    }
}

/// The `[[workspace]]` rules Umbriel has loaded, from this app and the user.
#[derive(Default, Deserialize)]
struct ActiveRules {
    /// Set at runtime instead of by the config files.
    #[serde(rename = "override")]
    overridden: bool,
    value: Vec<Value>,
}

impl ActiveRules {
    fn declares(&self, name: &str) -> bool {
        self.value.iter().any(|rule| rule["name"] == name)
    }
}

/// The include, locked for a change, with the rules of this compositor run.
struct Opened<'a> {
    path: &'a Path,
    session: String,
    /// The content to restore when Umbriel does not apply the change.
    old: String,
    rules: Rules,
    _lock: File,
}

/// Point each rule at the output its workspace is on now. A rule pins its
/// workspace, so one left behind by a move would pull the workspace back on
/// the next reload. A rule whose own output is disconnected stays as it is:
/// Umbriel parks the workspace elsewhere and returns it with the output.
fn reconcile(rules: &mut Rules, live: &[NativeWorkspace]) {
    for (name, rule) in rules {
        let mut named = live.iter().filter(|w| w.named && w.name == *name);
        let (Some(ws), None) = (named.next(), named.next()) else {
            continue;
        };
        if ws.output != rule.output && live.iter().any(|w| w.output == rule.output) {
            rule.output.clone_from(&ws.output);
        }
    }
}

fn replace(path: &Path, content: &str) -> anyhow::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = File::options().write(true).create_new(true).open(&temp)?;
    let result = file
        .write_all(content.as_bytes())
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("replace {}", path.display()))
}

impl Client {
    pub fn from_env() -> Option<Self> {
        let socket = std::env::var_os("UMBRIEL_SOCKET")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
                let display = std::env::var("WAYLAND_DISPLAY").ok()?;
                Some(dir.join(format!("umbriel-{display}.sock")))
            })?;
        let include = std::env::var_os("NDW_UMBRIEL_INCLUDE")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty())?;
                Some(default_include(Path::new(&dir)))
            });
        let transport = Arc::new(SocketTransport {
            socket: socket.clone(),
        });
        Some(Self::new(transport, socket, include, TIMING))
    }

    fn new(
        transport: Arc<dyn Transport>,
        socket: PathBuf,
        include: Option<PathBuf>,
        timing: Timing,
    ) -> Self {
        Self {
            transport,
            socket,
            include,
            ids: Mutex::default(),
            spares: Spares::new(),
            timing,
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether Umbriel answers on the socket. Says why when something else
    /// than a missing compositor keeps it from doing so.
    pub fn is_running(&self) -> bool {
        // Not parsed: an unexpected listing is an error of its own later, not
        // a reason to take the session for Niri's.
        let Err(e) = self.transport.request(&json!({"cmd":"workspaces"})) else {
            return true;
        };
        let absent = e.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
        });
        if !absent {
            eprintln!("warning: not using Umbriel: {e:#}");
        }
        false
    }

    fn request<T: DeserializeOwned>(&self, request: &Value) -> anyhow::Result<T> {
        query(&*self.transport, request)
    }

    fn act(&self, request: &Value) -> anyhow::Result<()> {
        self.transport.request(request).map(drop)
    }

    fn action(&self, action: &str) -> anyhow::Result<()> {
        self.act(&json!({"cmd":"action", "action":action}))
    }

    fn subscribe(&self, timeout: Duration) -> anyhow::Result<Stream> {
        let events = ["workspaces", "windows"];
        Ok(Stream::new(self.transport.subscribe(&events, timeout)?))
    }

    fn workspaces(&self) -> anyhow::Result<Vec<NativeWorkspace>> {
        let mut workspaces = attached_workspaces(&*self.transport)?;
        workspaces.retain(|w| !w.lingers());
        Ok(workspaces)
    }

    /// The handle the overlay and the spares know workspace `ws` by.
    fn handle(&self, ws: &NativeWorkspace) -> u64 {
        self.ids.lock().unwrap().id(false, &ws.id)
    }

    fn workspace_by_id(&self, id: u64) -> anyhow::Result<NativeWorkspace> {
        self.workspaces()?
            .into_iter()
            .find(|w| self.ids.lock().unwrap().matches(id, false, &w.id))
            .context("workspace is no longer available")
    }

    fn workspace_action(&self, action: &str, ws: &NativeWorkspace) -> anyhow::Result<()> {
        if ws.named {
            self.act(&json!({"cmd":"action", "action":action, "workspace":ws.name}))
        } else {
            self.act(
                &json!({"cmd":"action", "action":action, "workspace":ws.index, "output":ws.output}),
            )
        }
    }

    /// Show `ws` on the output it is on and focus it there. By position:
    /// switching by name brings it here under `cross_output_switch = "pull"`.
    fn show(&self, ws: &NativeWorkspace) -> anyhow::Result<()> {
        self.act(&json!({
            "cmd": "action",
            "action": "workspace-switch",
            "workspace": ws.index,
            "output": ws.output,
        }))
    }

    /// Bring the workspace `name` to `output`, which shows and focuses it.
    fn move_to_output(&self, name: &str, output: &str) -> anyhow::Result<()> {
        self.act(&json!({
            "cmd": "action",
            "action": "workspace-move-to-output",
            "destination": output,
            "workspace": name,
        }))
    }

    fn scratchpad_names(&self) -> anyhow::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Active {
            value: Option<Vec<Definition>>,
        }
        #[derive(Deserialize)]
        struct Definition {
            name: String,
        }
        let active = match self.request(&json!({"cmd":"config-get", "args":["scratchpad"]})) {
            // How Umbriel answers when its config has no `[[scratchpad]]`.
            Err(e) if format!("{e:#}").contains("unknown config key") => Active { value: None },
            active => active?,
        };
        let names: Vec<String> = active
            .value
            .unwrap_or_default()
            .into_iter()
            .map(|pad| pad.name)
            .collect();
        // Umbriel has this one until the config names any.
        Ok(if names.is_empty() {
            vec!["default".to_owned()]
        } else {
            names
        })
    }

    fn focused_window(&self, expected: Option<u64>) -> anyhow::Result<NativeWindow> {
        let window: NativeWindow = self.request(&json!({"cmd":"focused-window"}))?;
        if let Some(id) = expected {
            ensure!(
                self.ids.lock().unwrap().matches(id, true, &window.id),
                "focused window changed; reopen the grid before moving it"
            );
        }
        Ok(window)
    }

    /// Move `window` to `ws`. Umbriel's action names no window and takes the
    /// last focused one on any output, so that is made `window` first. It also
    /// brings back its workspace when creating `ws` showed that instead.
    fn move_to_workspace(
        &self,
        window: &NativeWindow,
        ws: &NativeWorkspace,
        follow: bool,
    ) -> anyhow::Result<()> {
        focus_window(&*self.transport, &window.id)?;
        let action = if follow {
            "window-move-to-workspace"
        } else {
            "window-move-to-workspace-silent"
        };
        self.workspace_action(action, ws)
    }

    fn include(&self) -> anyhow::Result<&Path> {
        let path = self.include.as_deref().context(
            "set XDG_RUNTIME_DIR or NDW_UMBRIEL_INCLUDE to manage named Umbriel workspaces",
        )?;
        ensure!(
            path.is_absolute(),
            "the workspace include {} must be an absolute path",
            path.display()
        );
        // Never written through a link: the target could be anyone's file.
        if let Ok(found) = fs::symlink_metadata(path) {
            ensure!(found.is_file(), "{} must be a regular file", path.display());
        }
        Ok(path)
    }

    /// The rules of this compositor run, for reading. None when the include
    /// is not there yet or an earlier run left it.
    fn rules(&self) -> anyhow::Result<Rules> {
        let path = self.include()?;
        let (owner, rules) =
            parse_include(&read_include(path)?).with_context(|| path.display().to_string())?;
        match owner {
            Some(owner) if owner != self.transport.session()? => Ok(Rules::new()),
            _ => Ok(rules),
        }
    }

    /// Lock the include for a change. Rules an earlier compositor run left
    /// behind are cleared first: Umbriel loaded them when it started, and
    /// their empty workspaces would pass for ones this run created.
    fn open(&self) -> anyhow::Result<Opened<'_>> {
        let path = self.include()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let lock = Self::lock(path)?;
        let session = self.transport.session()?;
        let mut old = read_include(path)?;
        let (owner, mut rules) = parse_include(&old).with_context(|| path.display().to_string())?;
        if owner.is_some_and(|owner| owner != session) {
            let stale = std::mem::take(&mut rules);
            old = render(&session, &rules)?;
            replace(path, &old)?;
            self.action("config-reload")?;
            // Best effort: a name also declared elsewhere stays.
            let _ = self.leave(|name| stale.contains_key(name)).and_then(|()| {
                self.wait_for(|| {
                    let live = self.workspaces()?;
                    let gone = !live.iter().any(|w| w.named && stale.contains_key(&w.name));
                    Ok(gone.then_some(()))
                })
            });
        }
        Ok(Opened {
            path,
            session,
            old,
            rules,
            _lock: lock,
        })
    }

    /// Clear what an earlier compositor run left in the include, before
    /// anything lists its leftover workspaces.
    pub fn start_session(&self) -> anyhow::Result<()> {
        if self.include.is_none() {
            return Ok(());
        }
        let path = self.include()?;
        let Ok((Some(owner), _)) = parse_include(&read_include(path)?) else {
            return Ok(());
        };
        if owner != self.transport.session()? {
            self.open()?;
        }
        Ok(())
    }

    fn lock(path: &Path) -> anyhow::Result<File> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("ndw-lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Poll `get` until it yields a value or the compositor had its time.
    fn wait_for<T>(&self, mut get: impl FnMut() -> anyhow::Result<Option<T>>) -> anyhow::Result<T> {
        let deadline = Instant::now() + self.timing.settle;
        loop {
            if let Some(value) = get()? {
                return Ok(value);
            }
            ensure!(Instant::now() < deadline, "timed out waiting for Umbriel");
            thread::sleep(self.timing.poll);
        }
    }

    fn active_rules(&self) -> anyhow::Result<ActiveRules> {
        match self.request(&json!({"cmd":"config-get", "args":["workspace"]})) {
            // How Umbriel answers when its config has no `[[workspace]]`.
            Err(e) if format!("{e:#}").contains("unknown config key") => Ok(ActiveRules::default()),
            active => active,
        }
    }

    /// Why Umbriel's active config disagrees with the include after a reload:
    /// `declared` says whether the include has a rule for `name`. `None` when
    /// the config matches it, so the cause lies elsewhere.
    fn unapplied(&self, path: &Path, name: &str, declared: bool) -> Option<String> {
        // Asked before the rollback, while the include still holds the change.
        let active = self.active_rules().ok()?;
        if active.overridden {
            return Some(
                "a runtime `umbriel config set workspace` override hides the config files; \
                 run `umbriel config unset workspace`"
                    .to_owned(),
            );
        }
        (active.declares(name) != declared).then(|| {
            format!(
                "Umbriel did not load {}. Either its config has an error (run `umbriel \
                 config validate`), or it does not include the file (see docs/umbriel.md)",
                path.display()
            )
        })
    }

    /// Rewrite the include when a workspace has left its rule's output, so
    /// that no later reload pulls it back.
    fn sync_rules(&self) -> anyhow::Result<()> {
        if self.include.is_none() {
            return Ok(());
        }
        let live = self.workspaces()?;
        let mut rules = self.rules()?;
        let before = rules.clone();
        reconcile(&mut rules, &live);
        if rules == before {
            return Ok(());
        }
        let include = self.open()?;
        let mut rules = include.rules.clone();
        reconcile(&mut rules, &live);
        if rules != include.rules {
            replace(include.path, &render(&include.session, &rules)?)?;
            self.action("config-reload")?;
        }
        Ok(())
    }

    /// Write `rules` to the opened include and reload; when `confirm` does
    /// not see their effect, put the previous content back.
    fn apply<T>(
        &self,
        include: &Opened<'_>,
        rules: &Rules,
        confirm: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        replace(include.path, &render(&include.session, rules)?)?;
        match self.action("config-reload").and_then(|()| confirm()) {
            Ok(result) => Ok(result),
            Err(e) => {
                if let Err(rollback) =
                    replace(include.path, &include.old).and_then(|()| self.action("config-reload"))
                {
                    bail!("{e:#}; restoring the previous include also failed: {rollback:#}");
                }
                Err(e)
            }
        }
    }

    /// Whether `ws` is nobody's: neither kept by a rule nor declared in the
    /// user's own config, which `persistent = false` there makes look alike.
    /// A workspace deleted while its program was starting comes back this way
    /// once the window opens. Never while a runtime override hides what the
    /// config declares.
    fn is_orphan(&self, ws: &NativeWorkspace) -> anyhow::Result<bool> {
        if !ws.named || ws.persistent {
            return Ok(false);
        }
        let active = self.active_rules()?;
        Ok(!active.overridden && !active.declares(&ws.name))
    }

    /// Give `ws`, one of the `live` workspaces, a rule again when it is an
    /// orphan. Returns whether it did.
    fn adopt(
        &self,
        include: &Opened<'_>,
        live: &[NativeWorkspace],
        ws: &NativeWorkspace,
        title: Option<String>,
    ) -> anyhow::Result<bool> {
        let name = &ws.name;
        if include.rules.contains_key(name) || !self.is_orphan(ws)? {
            return Ok(false);
        }
        let mut rules = include.rules.clone();
        reconcile(&mut rules, live);
        let rule = Managed {
            output: ws.output.clone(),
            title,
            cwd: None,
        };
        rules.insert(name.clone(), rule);
        self.apply(include, &rules, || {
            self.wait_for(|| Ok(find_named(&self.workspaces()?, name)?.filter(|w| w.persistent)))
                .map_err(|_| {
                    let reason = self
                        .unapplied(include.path, name, true)
                        .unwrap_or_else(|| "it ignores the rule".to_owned());
                    anyhow::anyhow!("Umbriel did not keep '{name}': {reason}")
                })
        })?;
        Ok(true)
    }

    fn create_or_find(
        &self,
        prefix: &str,
        ch: char,
        title: Option<&str>,
        cwd: Option<&str>,
        focus: bool,
    ) -> anyhow::Result<(NativeWorkspace, bool)> {
        let name = workspace_name(prefix, ch);
        if let Some(ws) = find_named(&self.workspaces()?, &name)? {
            if !self.is_orphan(&ws)? {
                if focus {
                    self.workspace_action("workspace-switch", &ws)?;
                }
                return Ok((ws, false));
            }
        }
        let include = self.open()?;
        let snapshot = self.workspaces()?;
        if let Some(ws) = find_named(&snapshot, &name)? {
            // It can be used without a rule too.
            if let Err(e) = self.adopt(&include, &snapshot, &ws, None) {
                eprintln!("warning: {e:#}");
            }
            if focus {
                self.workspace_action("workspace-switch", &ws)?;
            }
            return Ok((ws, false));
        }
        let output = snapshot
            .iter()
            .find(|w| w.focused)
            .context("no focused Umbriel output")?
            .output
            .clone();
        let mut rules = include.rules.clone();
        reconcile(&mut rules, &snapshot);
        rules.insert(
            name.clone(),
            Managed {
                output: output.clone(),
                title: title.map(str::to_owned),
                cwd: cwd.map(str::to_owned),
            },
        );
        let ws = self.apply(&include, &rules, || {
            let ws = self
                .wait_for(|| {
                    let ws = find_named(&self.workspaces()?, &name)?;
                    // A lingering workspace the rule revived stays where it was.
                    if ws.as_ref().is_some_and(|w| w.output != output) {
                        self.move_to_output(&name, &output)?;
                        return Ok(None);
                    }
                    Ok(ws)
                })
                .map_err(|_| {
                    let reason = self
                        .unapplied(include.path, &name, true)
                        .unwrap_or_else(|| {
                            format!(
                                "Umbriel has the rule but made no workspace; output '{output}' \
                             needs `workspaces = \"dynamic\"`"
                            )
                        });
                    anyhow::anyhow!("'{name}' did not appear on '{output}': {reason}")
                })?;
            if focus && !ws.focused {
                self.workspace_action("workspace-switch", &ws)?;
                self.wait_for(|| {
                    Ok(self
                        .workspaces()?
                        .into_iter()
                        .find(|w| w.id == ws.id && w.focused))
                })
                .with_context(|| format!("Umbriel did not focus '{name}'"))?;
            }
            Ok(ws)
        })?;
        // It is empty and may be unfocused until the caller fills it.
        self.spares.spare(self.handle(&ws), self.timing.settle);
        Ok((ws, true))
    }

    fn spawn(&self, argv: &[String]) -> anyhow::Result<()> {
        self.act(&json!({"cmd":"action", "action":"spawn", "command":shell_command(argv)}))
    }

    /// The directory recorded in the include for the workspace with key `ch`.
    fn cwd(&self, prefix: &str, ch: char) -> anyhow::Result<Option<PathBuf>> {
        let name = workspace_name(prefix, ch);
        Ok(self
            .rules()?
            .get(&name)
            .and_then(|entry| entry.cwd.as_deref())
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute()))
    }

    /// The windows that live on `ws`; a pinned one shows there without
    /// belonging to it.
    fn windows_on(&self, ws: &NativeWorkspace) -> anyhow::Result<Vec<NativeWindow>> {
        let windows: Vec<NativeWindow> = self.request(&json!({"cmd":"windows"}))?;
        Ok(windows
            .into_iter()
            .filter(|w| !w.pinned && w.workspace == ws.id)
            .collect())
    }

    /// Switch each output away from an empty workspace whose name is in
    /// `undeclared`: Umbriel keeps one that lost its rule while it is shown.
    /// Focus stays on its output.
    fn leave(&self, undeclared: impl Fn(&str) -> bool) -> anyhow::Result<()> {
        let live = self.workspaces()?;
        let leaving = |w: &NativeWorkspace| w.named && w.window_count == 0 && undeclared(&w.name);
        let mut left = false;
        for ws in live.iter().filter(|w| w.active && leaving(w)) {
            let next = live
                .iter()
                .filter(|w| w.output == ws.output && w.id != ws.id && !leaving(w))
                .min_by_key(|w| (!w.previous, w.index.abs_diff(ws.index)));
            if let Some(next) = next {
                self.show(next)?;
                left = true;
            }
        }
        // Switching on another output took the focus there.
        match live.iter().find(|w| w.focused && !leaving(w)) {
            Some(focused) if left => self.show(focused),
            _ => Ok(()),
        }
    }

    /// Drop the rule of the workspace for `ch`, which must be empty, and wait
    /// for Umbriel to remove it. Returns `false` when it has no rule (any more):
    /// an orphan is removed too, but was reported when it lost its rule.
    ///
    /// Umbriel keeps a workspace that loses its rule while it has windows, so
    /// emptiness is checked under the include's lock. So is what cleanup
    /// `listed`: a workspace that is shown by now stays, where a delete, which
    /// listed nothing, removes it all the same.
    fn retire(&self, prefix: &str, ch: char, listed: Option<&Removable>) -> anyhow::Result<bool> {
        let include = self.open()?;
        let name = workspace_name(prefix, ch);
        let mut rules = include.rules.clone();
        let had_rule = rules.remove(&name).is_some();
        let workspaces = self.workspaces()?;
        reconcile(&mut rules, &workspaces);
        let ws = find_named(&workspaces, &name)?;
        if let Some(ws) = &ws {
            if listed.is_some_and(|listed| ws.active || self.handle(ws) != listed.id) {
                return Ok(false);
            }
            if !had_rule && !self.is_orphan(ws)? {
                return Ok(false);
            }
            let open = self.windows_on(ws)?.len();
            ensure!(open == 0, "'{name}' has {open} window(s); it stays");
        }
        let gone = || {
            self.wait_for(|| {
                let ws = find_named(&self.workspaces()?, &name)?;
                Ok(ws.is_none().then_some(()))
            })
        };
        if !had_rule {
            if ws.is_some() {
                self.leave(|undeclared| undeclared == name)?;
                gone().with_context(|| format!("Umbriel did not remove '{name}'"))?;
            }
            return Ok(false);
        }
        self.apply(&include, &rules, || {
            // Left only once the rule is gone, so a failed delete moves nobody.
            self.wait_for(|| {
                let ws = find_named(&self.workspaces()?, &name)?;
                Ok(ws.is_none_or(|w| !w.persistent).then_some(()))
            })
            .and_then(|()| match listed {
                // Shown only now: it outlives the wait, which brings its rule back.
                Some(_) => Ok(()),
                None => self.leave(|undeclared| undeclared == name),
            })
            .and_then(|()| gone())
            .map_err(|_| {
                let reason = self
                    .unapplied(include.path, &name, false)
                    .unwrap_or_else(|| "it still has the workspace".to_owned());
                anyhow::anyhow!("Umbriel did not retire '{name}': {reason}")
            })
        })?;
        Ok(true)
    }

    fn include_content(&self) -> Option<String> {
        fs::read_to_string(self.include.as_ref()?).ok()
    }
}

impl cleanup::Source for &Client {
    fn subscribe(&mut self, timeout: Duration) -> anyhow::Result<Stream> {
        Client::subscribe(self, timeout)
    }

    fn before_pass(&mut self) -> anyhow::Result<()> {
        // A workspace moved with Umbriel's own binds leaves its rule behind.
        self.sync_rules()
    }

    /// Only app-owned workspaces count.
    fn removable(&mut self, prefix: &str) -> anyhow::Result<Vec<Removable>> {
        if self.include.is_none() {
            return Ok(Vec::new());
        }
        let rules = self.rules()?;
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        let workspaces = self.workspaces()?;
        let windows: Vec<NativeWindow> = self.request(&json!({"cmd":"windows"}))?;
        Ok(workspaces
            .iter()
            .filter(|ws| ws.named && !ws.focused && !ws.active)
            .filter(|ws| !windows.iter().any(|w| !w.pinned && w.workspace == ws.id))
            .filter_map(|ws| {
                let rule = rules.get(&ws.name)?;
                let (key, _) = parse_dynamic_name(&ws.name, prefix)?;
                Some(Removable {
                    id: self.handle(ws),
                    key,
                    name: workspace_name_with_title(prefix, key, rule.title.as_deref()),
                    cwd: rule.cwd.as_ref().map(PathBuf::from),
                })
            })
            .collect())
    }

    fn remove(&mut self, prefix: &str, workspace: &Removable) -> anyhow::Result<bool> {
        self.retire(prefix, workspace.key, Some(workspace))
    }

    fn spawn(&mut self, argv: &[String]) -> anyhow::Result<()> {
        Client::spawn(self, argv)
    }
}

impl Backend for Client {
    fn list_workspaces(&self) -> anyhow::Result<Vec<Workspace>> {
        let mut workspaces = self.workspaces()?;
        let titles = self.rules().unwrap_or_default();
        // Same-named static targets on the focused output come first, which
        // must match the choice `workspace_id_by_name` makes.
        let output = workspaces
            .iter()
            .find(|w| w.focused)
            .map(|w| w.output.clone());
        workspaces.sort_by(|a, b| {
            (Some(&a.output) != output.as_ref(), &a.output, a.index).cmp(&(
                Some(&b.output) != output.as_ref(),
                &b.output,
                b.index,
            ))
        });
        let mut ids = self.ids.lock().unwrap();
        Ok(workspaces
            .into_iter()
            .map(|w| Workspace {
                id: ids.id(false, &w.id),
                idx: w.index,
                name: w.named.then(|| {
                    titles
                        .get(&w.name)
                        .and_then(|m| m.title.as_deref())
                        .map_or_else(|| w.name.clone(), |t| format!("{} {t}", w.name))
                }),
                output: Some(w.output),
                is_focused: w.focused,
                is_active: w.active,
                is_urgent: w.urgent,
                active_window_id: (!w.focused_window.is_empty())
                    .then(|| ids.id(true, &w.focused_window)),
            })
            .collect())
    }

    fn list_windows(&self) -> anyhow::Result<Vec<Window>> {
        let windows: Vec<NativeWindow> = self.request(&json!({"cmd":"windows"}))?;
        let mut ids = self.ids.lock().unwrap();
        Ok(windows
            .into_iter()
            .filter(|w| !w.pinned && !w.workspace.is_empty())
            .map(|w| Window {
                id: ids.id(true, &w.id),
                app_id: (!w.app_id.is_empty()).then_some(w.app_id),
                workspace_id: Some(ids.id(false, &w.workspace)),
                is_urgent: false, // Umbriel exposes aggregate urgency on the workspace.
            })
            .collect())
    }

    fn same_workspace_name(&self, a: &str, b: &str) -> bool {
        a == b
    }

    fn workspace_id_by_name(&self, name: &str) -> anyhow::Result<u64> {
        let workspaces = self.workspaces()?;
        let mut matches = workspaces.iter().filter(|w| w.named && w.name == name);
        let first = matches
            .next()
            .with_context(|| format!("workspace '{name}' not found"))?;
        let preferred = workspaces.iter().find(|w| w.focused).map(|w| &w.output);
        let ws = if let Some(second) = matches.next() {
            [first, second]
                .into_iter()
                .chain(matches)
                .find(|w| Some(&w.output) == preferred)
                .with_context(|| format!("workspace '{name}' exists on multiple outputs"))?
        } else {
            first
        };
        Ok(self.ids.lock().unwrap().id(false, &ws.id))
    }

    fn focus_workspace_by_id(&self, id: u64) -> anyhow::Result<()> {
        self.workspace_action("workspace-switch", &self.workspace_by_id(id)?)
    }

    fn move_window_to_workspace_by_id(
        &self,
        id: u64,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<()> {
        let ws = self.workspace_by_id(id)?;
        self.move_to_workspace(&self.focused_window(window)?, &ws, follow)
    }

    fn dynamic_workspace_exists(&self, prefix: &str, ch: char) -> anyhow::Result<bool> {
        Ok(find_named(&self.workspaces()?, &workspace_name(prefix, ch))?.is_some())
    }

    fn move_workspace_to_focused_output(&self, prefix: &str, ch: char) -> anyhow::Result<()> {
        let name = workspace_name(prefix, ch);
        let workspaces = self.workspaces()?;
        let (Some(ws), Some(current)) = (
            find_named(&workspaces, &name)?,
            workspaces.iter().find(|w| w.focused),
        ) else {
            return Ok(());
        };
        let target = &current.output;
        if ws.output == *target {
            return Ok(());
        }
        self.move_to_output(&name, target)?;
        self.wait_for(|| {
            Ok(find_named(&self.workspaces()?, &name)?
                .filter(|w| w.output == *target)
                .map(drop))
        })
        .with_context(|| format!("Umbriel did not move '{name}' to '{target}'"))?;
        // Its rule still names the old output.
        self.sync_rules()
    }

    fn retitle_workspace(
        &self,
        prefix: &str,
        target: WorkspaceSelector,
        title: Option<&str>,
    ) -> anyhow::Result<char> {
        let include = self.open()?;
        let workspaces = self.workspaces()?;
        let name = match target {
            WorkspaceSelector::Key(ch) => workspace_name(prefix, ch),
            WorkspaceSelector::Focused => workspaces
                .iter()
                .find(|w| w.focused && w.named)
                .context("focused workspace is not an app-owned dynamic workspace")?
                .name
                .clone(),
        };
        let (ch, None) = parse_dynamic_name(&name, prefix).context("not a dynamic workspace")?
        else {
            bail!("not an app-owned dynamic workspace");
        };
        let ws = find_named(&workspaces, &name)?
            .with_context(|| format!("workspace '{name}' not found"))?;
        let title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if self.adopt(&include, &workspaces, &ws, title.clone())? {
            return Ok(ch);
        }
        let mut rules = include.rules.clone();
        reconcile(&mut rules, &workspaces);
        rules
            .get_mut(&name)
            .context("workspace is not app-owned")?
            .title = title;
        // The rules still describe what is there, so Umbriel changes nothing.
        replace(include.path, &render(&include.session, &rules)?)?;
        Ok(ch)
    }

    fn recorded_cwd(&self, prefix: &str, ch: char, _name: &str) -> anyhow::Result<Option<PathBuf>> {
        self.cwd(prefix, ch)
    }

    fn switch_workspace(&self, create: &Create<'_>) -> anyhow::Result<Switched> {
        // The native name carries no title; the include keeps it.
        let title = parse_dynamic_name(create.ws_name, create.prefix).and_then(|(_, title)| title);
        let (ws, created) =
            self.create_or_find(create.prefix, create.ch, title, create.cwd, true)?;
        let mut background = None;
        if created {
            let commands: Vec<Vec<String>> = create
                .commands
                .iter()
                .filter(|c| !c.is_empty())
                .cloned()
                .collect();
            // It stays empty until a program maps a window, which the daemon's
            // cleanup would take for abandoned once the user switches away.
            if !commands.is_empty() {
                self.spares.spare_starting(self.handle(&ws));
            }
            for command in &commands {
                self.spawn(command)?;
            }
            let any_missing = commands.iter().any(|c| programs::is_missing(&c[0]));
            if commands.len() >= 2 || any_missing {
                let order = ColumnOrder {
                    transport: self.transport.clone(),
                    workspace: ws.id,
                    commands,
                    timing: self.timing,
                };
                background = Some(Box::new(move || order.run()) as Background);
            }
        }
        Ok(Switched {
            created,
            background,
        })
    }

    fn move_window(
        &self,
        prefix: &str,
        ch: char,
        _ws_name: &str,
        window: Option<u64>,
        follow: bool,
    ) -> anyhow::Result<bool> {
        let focused = self.focused_window(window)?;
        let (ws, created) = self.create_or_find(prefix, ch, None, None, false)?;
        self.move_to_workspace(&focused, &ws, follow)?;
        Ok(created)
    }

    fn list_scratchpads(&self) -> anyhow::Result<Vec<Scratchpad>> {
        let windows: Vec<NativeWindow> = self.request(&json!({"cmd":"windows"}))?;
        let pads = self.scratchpad_names()?.into_iter().map(|name| {
            let held = || windows.iter().filter(|w| w.scratchpad == name);
            Scratchpad {
                window_count: held().count(),
                is_visible: held().any(|w| w.visible),
                is_urgent: held().any(|w| w.urgent),
                name,
            }
        });
        Ok(pads.collect())
    }

    fn check_scratchpad(&self, name: &str) -> anyhow::Result<()> {
        let names = self.scratchpad_names()?;
        // Umbriel accepts an unknown name and does nothing.
        ensure!(
            names.iter().any(|known| known == name),
            "Umbriel has no scratchpad '{name}' (known: {})",
            names.join(", ")
        );
        Ok(())
    }

    fn toggle_scratchpad(&self, name: &str) -> anyhow::Result<()> {
        self.check_scratchpad(name)?;
        self.act(&json!({"cmd":"action", "action":"scratchpad-toggle", "scratchpad":name}))
    }

    fn move_window_to_scratchpad(&self, name: &str, window: Option<u64>) -> anyhow::Result<()> {
        let window = self.focused_window(window)?;
        // The action would take the window behind it on the workspace.
        ensure!(
            window.scratchpad.is_empty(),
            "the focused window is already in scratchpad '{}'",
            window.scratchpad
        );
        self.check_scratchpad(name)?;
        // It takes the focused window of the workspace the pointer is on.
        let elsewhere = self
            .workspaces()?
            .into_iter()
            .find(|ws| !window.pinned && ws.id == window.workspace && !ws.focused);
        if let Some(ws) = elsewhere {
            self.show(&ws)?;
        }
        focus_window(&*self.transport, &window.id)?;
        self.act(&json!({
            "cmd": "action",
            "action": "window-move-to-scratchpad",
            "scratchpad": name,
        }))
    }

    fn begin_delete(&self, prefix: &str, ch: char) -> anyhow::Result<PendingDelete> {
        let name = workspace_name(prefix, ch);
        let ws = find_named(&self.workspaces()?, &name)?
            .with_context(|| format!("workspace '{name}' not found"))?;
        let rules = self.rules()?;
        let rule = rules.get(&name);
        ensure!(
            rule.is_some() || self.is_orphan(&ws)?,
            "workspace '{name}' is not app-owned; remove it from your Umbriel config"
        );
        for window in self.windows_on(&ws)? {
            // One that closed by itself meanwhile is unknown by now. Whatever
            // is left open, `finish_delete` waits for and reports.
            let _ = self.act(&json!({"cmd":"action", "action":"window-close", "window":window.id}));
        }
        self.spares
            .spare_closing(self.handle(&ws), self.timing.close);
        Ok(PendingDelete {
            id: self.handle(&ws),
            name: workspace_name_with_title(prefix, ch, rule.and_then(|r| r.title.as_deref())),
            cwd: rule.and_then(|r| r.cwd.as_ref()).map(PathBuf::from),
        })
    }

    fn finish_delete(
        &self,
        prefix: &str,
        ch: char,
        pending: &PendingDelete,
    ) -> anyhow::Result<bool> {
        let name = workspace_name(prefix, ch);
        wait_until_closed(&pending.name, self.timing.close, self.timing.poll, || {
            // Every window counts, so a save prompt opened meanwhile also keeps it.
            match find_named(&self.workspaces()?, &name)? {
                Some(ws) => Ok(self.windows_on(&ws)?.len()),
                None => Ok(0),
            }
        })?;
        self.retire(prefix, ch, None)
    }

    fn spares(&self) -> &Spares {
        &self.spares
    }

    fn run_overlay_event_stream(&self, alive: &AtomicBool, on_event: &mut dyn FnMut(OverlayEvent)) {
        let mut include = self.include_content();
        let classify = |line: Option<&[u8]>| {
            if line.is_some() {
                return Some(OverlayEvent::Structural);
            }
            // An overlay-only rename from a separate CLI has no IPC event.
            let current = self.include_content();
            (std::mem::replace(&mut include, current) != include)
                .then_some(OverlayEvent::Structural)
        };
        events::forward_to_overlay(
            alive,
            || self.subscribe(events::OVERLAY_TIMEOUT),
            classify,
            on_event,
        );
    }

    fn spawn(&self, argv: &[String]) -> anyhow::Result<()> {
        Client::spawn(self, argv)
    }

    fn run_cleanup(&self, config: &mut dyn FnMut() -> Option<CleanupConfig>) {
        cleanup::run(&mut &*self, &self.spares, config);
    }
}

fn find_named(
    workspaces: &[NativeWorkspace],
    name: &str,
) -> anyhow::Result<Option<NativeWorkspace>> {
    let mut matches = workspaces.iter().filter(|w| w.named && w.name == name);
    let first = matches.next();
    ensure!(
        matches.next().is_none(),
        "workspace name '{name}' is ambiguous across Umbriel outputs"
    );
    Ok(first.cloned())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const FAST: Timing = Timing {
        settle: Duration::from_millis(60),
        close: Duration::from_millis(60),
        poll: Duration::from_millis(2),
        open: Duration::from_millis(300),
        stable: Duration::from_millis(10),
    };

    #[expect(
        clippy::struct_excessive_bools,
        reason = "independent workspace states"
    )]
    struct FakeWorkspace {
        id: String,
        name: String,
        named: bool,
        output: String,
        /// One column each, left to right.
        windows: Vec<String>,
        /// Its last focused window; the first one until another is.
        focused_window: Option<String>,
        /// Named by a rule of the include, so a reload without it retires it.
        declared: bool,
        persistent: bool,
        /// A program spawned here has opened no window yet.
        reserved: bool,
    }

    impl FakeWorkspace {
        fn focused_window(&self) -> Option<&String> {
            let focused = self.focused_window.as_ref();
            focused
                .filter(|id| self.windows.contains(id))
                .or(self.windows.first())
        }

        /// A window's app id is its id up to the dash.
        fn window_json(&self, id: &str) -> Value {
            json!({
                "id": id,
                "app_id": id.split('-').next(),
                "workspace": self.id,
                "pinned": false,
                "column": self.windows.iter().position(|w| w == id),
                "scratchpad": "",
                "visible": true,
                "urgent": false,
            })
        }
    }

    /// A scripted Umbriel: two outputs with one workspace each, an include it
    /// applies on `config-reload`, and the actions the client sends.
    struct World {
        include: PathBuf,
        /// Whether the compositor's config includes the file at all.
        registered: bool,
        /// A runtime `config set workspace` shadows every config file.
        overridden: bool,
        /// Outputs with a fixed workspace list, where a rule creates nothing.
        fixed: BTreeSet<String>,
        outputs: Vec<String>,
        workspaces: Vec<FakeWorkspace>,
        /// Window ids, the last focused one first, as `windows` lists them.
        recent: Vec<String>,
        /// The active workspace's id per output.
        active: BTreeMap<String, String>,
        /// The id each output showed before its active one.
        previous: BTreeMap<String, String>,
        /// Names of workspaces that are on no output.
        unattached: Vec<String>,
        focused_output: String,
        /// The rules the last reload applied.
        rules: Vec<(String, String)>,
        /// Names declared in the user's own config.
        own_rules: Vec<String>,
        next: u32,
        spawned: Vec<String>,
        /// The configured scratchpads: whether each is shown, and its windows.
        scratchpads: BTreeMap<String, (bool, Vec<String>)>,
        /// The window that has the keyboard when it is not the one of the
        /// workspace the pointer is on.
        keyboard: Option<String>,
        /// `cross_output_switch = "pull"`.
        pull: bool,
        /// Windows that ignore a request to close.
        stubborn: BTreeSet<String>,
        /// Apps that quit, with all their windows, when one is closed.
        quitting: BTreeSet<String>,
        /// Which run of the compositor this is.
        session: String,
        /// A workspace id the user switches to just before the next reload.
        switch_on_reload: Option<String>,
    }

    impl World {
        fn new(include: PathBuf) -> Self {
            let mut world = Self {
                include,
                registered: true,
                overridden: false,
                fixed: BTreeSet::new(),
                outputs: vec!["OUT-1".into(), "OUT-2".into()],
                workspaces: Vec::new(),
                recent: Vec::new(),
                active: BTreeMap::new(),
                previous: BTreeMap::new(),
                unattached: Vec::new(),
                focused_output: "OUT-1".into(),
                rules: Vec::new(),
                own_rules: Vec::new(),
                next: 0,
                spawned: Vec::new(),
                scratchpads: BTreeMap::new(),
                keyboard: None,
                pull: false,
                stubborn: BTreeSet::new(),
                quitting: BTreeSet::new(),
                session: "run-1".into(),
                switch_on_reload: None,
            };
            for output in world.outputs.clone() {
                let id = world.add(None, &output, false);
                world.active.insert(output, id);
            }
            world
        }

        fn add(&mut self, name: Option<&str>, output: &str, declared: bool) -> String {
            self.next += 1;
            let id = format!("{output}:{}", self.next);
            self.workspaces.push(FakeWorkspace {
                id: id.clone(),
                name: name.unwrap_or_default().to_owned(),
                named: name.is_some(),
                output: output.to_owned(),
                windows: Vec::new(),
                focused_window: None,
                declared,
                persistent: name.is_some(),
                reserved: false,
            });
            id
        }

        fn named(&self, name: &str) -> Option<&FakeWorkspace> {
            self.workspaces.iter().find(|w| w.named && w.name == name)
        }

        fn focused(&self) -> &FakeWorkspace {
            let id = &self.active[&self.focused_output];
            self.workspaces.iter().find(|w| w.id == *id).unwrap()
        }

        fn open_window(&mut self, workspace: &str) -> String {
            self.open_app(workspace, "window")
        }

        /// Open a window of `app` as the last column of `workspace`, where it
        /// takes the focus.
        fn open_app(&mut self, workspace: &str, app: &str) -> String {
            self.next += 1;
            let window = format!("{app}-{}", self.next);
            let ws = self
                .workspaces
                .iter_mut()
                .find(|w| w.named && w.name == workspace)
                .unwrap();
            ws.windows.push(window.clone());
            ws.focused_window = Some(window.clone());
            self.promote(&window);
            window
        }

        /// Make `window` the last focused one.
        fn promote(&mut self, window: &str) {
            self.recent.retain(|id| id != window);
            self.recent.insert(0, window.to_owned());
        }

        /// Move a workspace to `output` without showing it there.
        fn move_to_output(&mut self, name: &str, output: &str) {
            let ws = self.named(name).unwrap();
            let (from, id) = (ws.output.clone(), ws.id.clone());
            self.deactivate(&from, &id);
            let ws = self.workspaces.iter_mut().find(|w| w.id == id).unwrap();
            ws.output = output.to_owned();
        }

        /// Unplug `output`: its named workspaces park on `fallback`.
        fn disconnect(&mut self, output: &str, fallback: &str) {
            self.outputs.retain(|o| o != output);
            self.active.remove(output);
            self.workspaces.retain(|w| w.output != output || w.named);
            for ws in self.workspaces.iter_mut().filter(|w| w.output == output) {
                ws.output = fallback.to_owned();
            }
            self.focused_output = fallback.to_owned();
        }

        /// Make another workspace of `output` active when `id` is leaving it.
        fn deactivate(&mut self, output: &str, id: &str) {
            if self.active[output] == id {
                let other = self
                    .workspaces
                    .iter()
                    .find(|w| w.output == output && w.id != id)
                    .unwrap();
                self.active.insert(output.to_owned(), other.id.clone());
            }
        }

        fn workspaces_json(&self) -> Value {
            let list: Vec<Value> = self
                .workspaces
                .iter()
                .map(|ws| {
                    let index = self
                        .workspaces
                        .iter()
                        .filter(|w| w.output == ws.output)
                        .position(|w| w.id == ws.id)
                        .unwrap()
                        + 1;
                    let active = self.active[&ws.output] == ws.id;
                    json!({
                        "id": ws.id,
                        "name": if ws.named { ws.name.clone() } else { index.to_string() },
                        "named": ws.named,
                        "index": index,
                        "output": ws.output,
                        "focused": active && ws.output == self.focused_output,
                        "active": active,
                        "urgent": false,
                        "focused_window": ws.focused_window().cloned().unwrap_or_default(),
                        "layout": "scrolling",
                        "window_count": ws.windows.len(),
                        "persistent": ws.persistent,
                        "previous": !active && self.previous.get(&ws.output) == Some(&ws.id),
                    })
                })
                .chain(self.unattached.iter().map(|name| {
                    json!({
                        "id": name,
                        "name": name,
                        "named": true,
                        "index": null,
                        "output": null,
                        "focused": false,
                        "active": false,
                        "urgent": false,
                        "focused_window": "",
                        "layout": "scrolling",
                        "window_count": 1,
                        "persistent": true,
                        "previous": false,
                    })
                }))
                .collect();
            json!(list)
        }

        fn windows_json(&self) -> Value {
            let mut on_workspaces: Vec<(&FakeWorkspace, &String)> = self
                .workspaces
                .iter()
                .flat_map(|ws| ws.windows.iter().map(move |id| (ws, id)))
                .collect();
            on_workspaces.sort_by_key(|(_, id)| self.recent.iter().position(|r| r == *id));
            let list: Vec<Value> = on_workspaces
                .into_iter()
                .map(|(ws, id)| ws.window_json(id))
                .chain(
                    self.scratchpads
                        .iter()
                        .flat_map(|(name, (shown, windows))| {
                            windows.iter().map(move |id| {
                                json!({
                                    "id": id,
                                    "app_id": "",
                                    "workspace": "",
                                    "pinned": false,
                                    "column": -1,
                                    "scratchpad": name,
                                    "visible": shown,
                                    "urgent": false,
                                })
                            })
                        }),
                )
                .collect();
            json!(list)
        }

        /// Apply the include like Umbriel does: a changed rule set declares
        /// new names on their rule's output, and retires names without a rule
        /// once they are left. Nothing happens when the config does
        /// not include the file or the file does not parse.
        fn reload(&mut self) {
            if let Some(id) = self.switch_on_reload.take() {
                self.focus(&id);
            }
            if !self.registered || self.overridden {
                return;
            }
            let text = fs::read_to_string(&self.include).unwrap_or_default();
            let Ok(document) = text.parse::<toml::Table>() else {
                return;
            };
            let rules: Vec<(String, String)> = document
                .get("workspace")
                .and_then(toml::Value::as_array)
                .map(|rules| {
                    rules
                        .iter()
                        .map(|rule| {
                            (
                                rule["name"].as_str().unwrap().to_owned(),
                                rule["home_output"].as_str().unwrap().to_owned(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            if rules == self.rules {
                return;
            }
            for ws in self.workspaces.iter_mut().filter(|w| w.named) {
                let declared = rules.iter().any(|(name, _)| *name == ws.name);
                // One declared in the user's own config stays persistent.
                ws.persistent = declared || (ws.persistent && !ws.declared);
                ws.declared = declared;
            }
            self.prune();
            for (name, output) in &rules {
                if !self.outputs.contains(output) {
                    continue;
                }
                // One that exists already stays on its output.
                if self.named(name).is_none() && !self.fixed.contains(output) {
                    self.add(Some(name), output, true);
                }
            }
            self.rules = rules;
        }

        /// Remove the retired workspaces nothing holds any more.
        fn prune(&mut self) {
            let active = &self.active;
            self.workspaces.retain(|w| {
                !w.named
                    || w.persistent
                    || w.reserved
                    || !w.windows.is_empty()
                    || active[&w.output] == w.id
            });
        }

        /// The workspace an action's `workspace` and `output` fields select.
        fn selected(&self, request: &Value) -> anyhow::Result<String> {
            let output = request["output"].as_str().unwrap_or(&self.focused_output);
            let on_output = || self.workspaces.iter().filter(|w| w.output == output);
            let found = match &request["workspace"] {
                Value::String(name) => {
                    ensure!(
                        request.get("output").is_none(),
                        "named workspaces are global"
                    );
                    self.named(name)
                }
                index => on_output().nth(index.as_u64().unwrap() as usize - 1),
            };
            Ok(found.context("Umbriel: unknown workspace")?.id.clone())
        }

        fn focus(&mut self, id: &str) {
            let output = self
                .workspaces
                .iter()
                .find(|w| w.id == id)
                .unwrap()
                .output
                .clone();
            let shown = self.active.insert(output.clone(), id.to_owned());
            if let Some(shown) = shown.filter(|shown| shown != id) {
                self.previous.insert(output.clone(), shown);
            }
            self.focused_output = output;
            if let Some(window) = self.focused().focused_window().cloned() {
                self.promote(&window);
            }
            self.prune();
        }

        fn close(&mut self, window: &str) -> anyhow::Result<()> {
            let ws = self
                .workspaces
                .iter_mut()
                .find(|w| w.windows.iter().any(|id| id == window))
                .with_context(|| format!("Umbriel: unknown window: {window}"))?;
            let app = window.split('-').next().unwrap();
            if self.quitting.contains(app) {
                ws.windows.retain(|id| id.split('-').next() != Some(app));
            } else if !self.stubborn.contains(window) {
                ws.windows.retain(|id| id != window);
            }
            self.prune();
            Ok(())
        }

        fn switch(&mut self, request: &Value) -> anyhow::Result<()> {
            let id = self.selected(request)?;
            if let (true, Some(name)) = (self.pull, request["workspace"].as_str()) {
                let here = self.focused_output.clone();
                if self.named(name).unwrap().output != here {
                    self.move_to_output(name, &here);
                }
            }
            self.focus(&id);
            Ok(())
        }

        fn action(&mut self, request: &Value) -> anyhow::Result<Value> {
            match request["action"].as_str().unwrap() {
                "config-reload" => self.reload(),
                "workspace-switch" => self.switch(request)?,
                action @ ("window-move-to-workspace" | "window-move-to-workspace-silent") => {
                    let target = self.selected(request)?;
                    // The last focused window that is shown on any output.
                    let shown = |ws: &&mut FakeWorkspace| self.active[&ws.output] == ws.id;
                    let mut sources: Vec<_> = self.workspaces.iter_mut().filter(shown).collect();
                    let window = self
                        .recent
                        .iter()
                        .find(|id| sources.iter().any(|ws| ws.windows.contains(id)))
                        .context("Umbriel: no focused window")?
                        .clone();
                    for source in &mut sources {
                        source.windows.retain(|id| *id != window);
                    }
                    let ws = self.workspaces.iter_mut().find(|w| w.id == target).unwrap();
                    ws.windows.push(window);
                    if action == "window-move-to-workspace" {
                        self.focus(&target);
                    }
                }
                "window-close" => self.close(request["window"].as_str().unwrap())?,
                "scratchpad-toggle" => {
                    let name = request["scratchpad"].as_str().unwrap();
                    if let Some((shown, _)) = self.scratchpads.get_mut(name) {
                        *shown = !*shown;
                    }
                }
                "window-move-to-scratchpad" => {
                    let id = self.focused().id.clone();
                    let ws = self.workspaces.iter_mut().find(|w| w.id == id).unwrap();
                    let window = ws.focused_window().unwrap().clone();
                    ws.windows.retain(|id| *id != window);
                    let name = request["scratchpad"].as_str().unwrap();
                    self.scratchpads.get_mut(name).unwrap().1.push(window);
                }
                "window-focus" => {
                    let window = request["window"].as_str().unwrap().to_owned();
                    let ws = self
                        .workspaces
                        .iter_mut()
                        .find(|w| w.windows.contains(&window))
                        .with_context(|| format!("Umbriel: unknown window: {window}"))?;
                    ws.focused_window = Some(window);
                    self.keyboard = None;
                    let id = ws.id.clone();
                    // The pointer, and with it the focused output, stays.
                    let pointer = self.focused_output.clone();
                    self.focus(&id);
                    self.focused_output = pointer;
                }
                action @ ("column-move-left" | "column-move-right") => {
                    let id = self.focused().id.clone();
                    let ws = self.workspaces.iter_mut().find(|w| w.id == id).unwrap();
                    let window = ws.focused_window().context("Umbriel: no focused window")?;
                    let from = ws.windows.iter().position(|w| w == window).unwrap();
                    let to = if action == "column-move-left" {
                        from - 1
                    } else {
                        from + 1
                    };
                    ws.windows.swap(from, to);
                }
                "workspace-move-to-output" => {
                    let destination = request["destination"].as_str().unwrap();
                    ensure!(
                        self.outputs.iter().any(|o| o == destination),
                        "Umbriel: unknown output: {destination}"
                    );
                    ensure!(
                        request.get("output").is_none(),
                        "named workspaces are global"
                    );
                    let name = request["workspace"].as_str().unwrap().to_owned();
                    self.move_to_output(&name, destination);
                    let id = self.named(&name).unwrap().id.clone();
                    self.focus(&id);
                }
                "spawn" => self
                    .spawned
                    .push(request["command"].as_str().unwrap().to_owned()),
                other => bail!("Umbriel: unknown action: {other}"),
            }
            Ok(Value::Null)
        }
    }

    struct Fake(Mutex<World>);

    impl Fake {
        fn world(&self) -> std::sync::MutexGuard<'_, World> {
            self.0.lock().unwrap()
        }
    }

    impl Transport for Fake {
        fn request(&self, request: &Value) -> anyhow::Result<Value> {
            let mut world = self.world();
            match request["cmd"].as_str().unwrap() {
                "workspaces" => Ok(world.workspaces_json()),
                "windows" => Ok(world.windows_json()),
                "focused-window" => {
                    if let Some(window) = &world.keyboard {
                        let windows = world.windows_json();
                        let mut windows = windows.as_array().unwrap().iter();
                        return Ok(windows.find(|w| w["id"] == **window).unwrap().clone());
                    }
                    let ws = world.focused();
                    let window = ws.focused_window().context("Umbriel: no focused window")?;
                    Ok(ws.window_json(window))
                }
                "action" => world.action(request),
                "config-get" if request["args"] == json!(["scratchpad"]) => {
                    ensure!(
                        !world.scratchpads.is_empty(),
                        "Umbriel: unknown config key: scratchpad"
                    );
                    let names = world.scratchpads.keys().map(|name| json!({"name": name}));
                    Ok(json!({"override": false, "value": names.collect::<Vec<_>>()}))
                }
                "config-get" => {
                    assert_eq!(request["args"], json!(["workspace"]));
                    let value: Vec<Value> = world
                        .rules
                        .iter()
                        .map(|(name, output)| json!({"name": name, "home_output": output}))
                        .chain(world.own_rules.iter().map(|name| json!({"name": name})))
                        .collect();
                    ensure!(
                        !value.is_empty() || world.overridden,
                        "Umbriel: unknown config key: workspace"
                    );
                    Ok(json!({"override": world.overridden, "value": value}))
                }
                other => bail!("Umbriel: unknown command: {other}"),
            }
        }

        fn session(&self) -> anyhow::Result<String> {
            Ok(self.world().session.clone())
        }

        fn subscribe(
            &self,
            _events: &[&str],
            _timeout: Duration,
        ) -> anyhow::Result<Box<dyn BufRead>> {
            bail!("the scripted compositor has no event stream")
        }
    }

    /// A client on a scripted compositor whose config includes an empty,
    /// app-owned file.
    fn session(label: &str) -> (Client, Arc<Fake>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ndw-umbriel-{label}-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let include = dir.join("workspaces.toml");
        fs::write(&include, "").unwrap();
        let fake = Arc::new(Fake(Mutex::new(World::new(include.clone()))));
        let client = Client::new(
            fake.clone(),
            PathBuf::from("/fake.sock"),
            Some(include.clone()),
            FAST,
        );
        (client, fake, include)
    }

    /// The rules in the include, whichever run wrote them.
    fn rules_in(include: &Path) -> Rules {
        parse_include(&fs::read_to_string(include).unwrap())
            .unwrap()
            .1
    }

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(str::to_owned).collect()
    }

    fn switch(client: &Client, ws_name: &str, commands: &[Vec<String>]) -> anyhow::Result<bool> {
        switch_in(client, ws_name, commands, None)
    }

    fn switch_in(
        client: &Client,
        ws_name: &str,
        commands: &[Vec<String>],
        cwd: Option<&str>,
    ) -> anyhow::Result<bool> {
        let (ch, _) = parse_dynamic_name(ws_name, "dyn-").unwrap();
        let create = Create {
            prefix: "dyn-",
            ch,
            ws_name,
            commands,
            cwd,
        };
        Ok(client.switch_workspace(&create)?.created)
    }

    #[test]
    fn creating_a_workspace_declares_focuses_and_spawns_once() {
        let (client, fake, include) = session("create");
        let commands = [argv("kitty --hold"), Vec::new()];
        assert!(switch(&client, "dyn-a Project", &commands).unwrap());
        {
            let world = fake.world();
            let ws = world.named("dyn-a").expect("declared by its native name");
            assert_eq!(ws.output, "OUT-1");
            assert_eq!(world.focused().id, ws.id);
            assert_eq!(world.spawned, ["exec 'kitty' '--hold'"]);
        }
        let rules = rules_in(&include);
        assert_eq!(rules["dyn-a"].title.as_deref(), Some("Project"));

        // Focus elsewhere; switching back finds it and spawns nothing more.
        fake.world().focus("OUT-2:2");
        assert!(!switch(&client, "dyn-a", &commands).unwrap());
        let world = fake.world();
        assert_eq!(world.focused().name, "dyn-a");
        assert_eq!(world.spawned.len(), 1);
    }

    /// Create dyn-a with `commands`, have `open` open their windows, and
    /// return the columns once they are ordered.
    fn ordered(
        label: &str,
        commands: &[&str],
        open: impl FnOnce(&Fake) + Send,
    ) -> (Vec<String>, Arc<Fake>) {
        let (client, fake, _) = session(label);
        let commands: Vec<Vec<String>> = commands.iter().map(|c| argv(c)).collect();
        let create = Create {
            prefix: "dyn-",
            ch: 'a',
            ws_name: "dyn-a",
            commands: &commands,
            cwd: None,
        };
        let background = client.switch_workspace(&create).unwrap().background;
        thread::scope(|scope| {
            scope.spawn(|| open(&fake));
            background.expect("several programs are ordered")();
        });
        let columns = fake.world().named("dyn-a").unwrap().windows.clone();
        let apps = columns.iter().map(|id| id.split('-').next().unwrap());
        (apps.map(str::to_owned).collect(), fake)
    }

    #[test]
    fn program_columns_follow_the_command_order() {
        let (columns, fake) = ordered("order", &["editor", "kitty", "firefox"], |fake| {
            for app in ["firefox", "kitty", "editor"] {
                fake.world().open_app("dyn-a", app);
            }
        });
        assert_eq!(columns, ["editor", "kitty", "firefox"]);
        // The window that had the focus keeps it.
        let world = fake.world();
        assert!(world
            .focused()
            .focused_window()
            .unwrap()
            .starts_with("editor"));
    }

    #[test]
    fn programs_with_one_app_id_keep_the_order_they_opened_in() {
        let (_, fake) = ordered("same-app", &["kitty one", "kitty two"], |fake| {
            for _ in 0..2 {
                fake.world().open_app("dyn-a", "kitty");
            }
        });
        // Listed last focused first, they would claim each other's column.
        assert!(fake.world().named("dyn-a").unwrap().windows.is_sorted());
    }

    #[test]
    fn a_late_program_is_ordered_once_it_opens() {
        let (columns, _) = ordered("late", &["wrapper", "kitty"], |fake| {
            fake.world().open_app("dyn-a", "kitty");
            thread::sleep(FAST.stable * 5);
            // No word of its command names this app, so kitty makes way for it.
            fake.world().open_app("dyn-a", "zed");
        });
        assert_eq!(columns, ["zed", "kitty"]);
    }

    #[test]
    fn a_program_that_is_not_installed_is_named() {
        let (client, fake, _) = session("missing");
        let run = |ws_name: &str, program: &str| {
            let commands = [argv(program)];
            let create = Create {
                prefix: "dyn-",
                ch: ws_name.chars().last().unwrap(),
                ws_name,
                commands: &commands,
                cwd: None,
            };
            client.switch_workspace(&create).unwrap().background
        };
        // One installed program leaves nothing to do.
        assert!(run("dyn-a", "/bin/sh").is_none());
        let watch = run("dyn-b", "/nonexistent/typo -x").unwrap();
        assert_eq!(watch(), ["/nonexistent/typo"]);
        // Some window opened, so it may have been found after all.
        let watch = run("dyn-c", "/nonexistent/typo").unwrap();
        fake.world().open_app("dyn-c", "zed");
        assert!(watch().is_empty());
    }

    #[test]
    fn columns_stay_when_the_user_left_the_workspace() {
        let (columns, fake) = ordered("left", &["editor", "kitty"], |fake| {
            let mut world = fake.world();
            world.open_app("dyn-a", "kitty");
            world.open_app("dyn-a", "editor");
            world.focus("OUT-2:2");
        });
        assert_eq!(columns, ["kitty", "editor"]);
        assert_eq!(fake.world().focused().id, "OUT-2:2");
    }

    #[test]
    fn windows_carry_their_app_and_the_id_the_workspace_names() {
        let (client, fake, _) = session("apps");
        switch(&client, "dyn-a", &[]).unwrap();
        fake.world().open_app("dyn-a", "kitty");
        let workspaces = client.list_workspaces().unwrap();
        let ws = workspaces.iter().find(|ws| ws.is_focused).unwrap();
        let windows = client.list_windows().unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].app_id.as_deref(), Some("kitty"));
        assert_eq!(windows[0].workspace_id, Some(ws.id));
        assert_eq!(Some(windows[0].id), ws.active_window_id);
    }

    #[test]
    fn scratchpads_are_listed_toggled_and_filled() {
        let (client, fake, _) = session("scratchpad");
        let names = |client: &Client| {
            let pads = client.list_scratchpads().unwrap();
            pads.into_iter().map(|pad| pad.name).collect::<Vec<_>>()
        };
        assert_eq!(names(&client), ["default"]);

        for name in ["git", "notes"] {
            fake.world()
                .scratchpads
                .insert(name.into(), Default::default());
        }
        assert_eq!(names(&client), ["git", "notes"]);
        switch(&client, "dyn-a", &[]).unwrap();
        fake.world().open_window("dyn-a");
        client.move_window_to_scratchpad("git", None).unwrap();
        client.toggle_scratchpad("git").unwrap();
        let pads = client.list_scratchpads().unwrap();
        assert!(pads[0].is_visible);
        assert_eq!(pads[0].window_count, 1);
        assert_eq!(pads[1].window_count, 0);
        // Its windows are on no workspace.
        assert!(client.list_windows().unwrap().is_empty());

        let error = client.toggle_scratchpad("nope").unwrap_err();
        assert!(
            format!("{error:#}").contains("known: git, notes"),
            "{error:#}"
        );
    }

    #[test]
    fn an_unregistered_include_rolls_back_and_spawns_nothing() {
        let (client, fake, include) = session("unregistered");
        fake.world().registered = false;
        let error = switch(&client, "dyn-z", &[argv("kitty")]).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("did not appear"), "{message}");
        assert!(message.contains("does not include the file"), "{message}");
        assert_eq!(fs::read_to_string(&include).unwrap(), "");
        assert!(fake.world().spawned.is_empty());
    }

    #[test]
    fn a_failed_create_names_what_ignored_the_include() {
        let (client, fake, _) = session("override");
        fake.world().overridden = true;
        let error = switch(&client, "dyn-z", &[]).unwrap_err();
        assert!(
            format!("{error:#}").contains("config unset workspace"),
            "{error:#}"
        );

        let (client, fake, _) = session("fixed");
        fake.world().fixed.insert("OUT-1".into());
        let error = switch(&client, "dyn-z", &[]).unwrap_err();
        assert!(
            format!("{error:#}").contains("workspaces = \"dynamic\""),
            "{error:#}"
        );
    }

    #[test]
    fn the_include_is_made_on_first_use() {
        let (client, fake, include) = session("first-use");
        fs::remove_dir_all(include.parent().unwrap()).unwrap();
        assert!(client.list_workspaces().is_ok());
        assert_eq!(client.cwd("dyn-", 'a').unwrap(), None);
        switch(&client, "dyn-a", &[]).unwrap();
        assert!(fake.world().named("dyn-a").is_some());
        assert_eq!(rules_in(&include).len(), 1);
    }

    #[test]
    fn rules_of_an_earlier_compositor_run_are_cleared() {
        let (client, fake, include) = session("restart");
        switch(&client, "dyn-a Old title", &[]).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        // The compositor restarts and loads the include its last run left.
        {
            let mut world = fake.world();
            *world = World::new(include.clone());
            world.session = "run-2".into();
            world.reload();
            assert!(world.named("dyn-a").is_some());
        }
        // The old rules describe nothing of this run.
        assert_eq!(client.rules().unwrap().len(), 0);
        client.start_session().unwrap();
        assert!(fake.world().named("dyn-a").is_none());
        assert!(fake.world().named("dyn-b").is_none());
        assert!(rules_in(&include).is_empty());

        // So the key creates a workspace again, programs included.
        assert!(switch(&client, "dyn-a", &[argv("kitty")]).unwrap());
        assert_eq!(fake.world().spawned, ["exec 'kitty'"]);
        assert_eq!(rules_in(&include)["dyn-a"].title, None);
        // A second start in the same run changes nothing.
        client.start_session().unwrap();
        assert!(fake.world().named("dyn-a").is_some());
    }

    #[test]
    fn a_header_from_before_runs_were_recorded_is_adopted() {
        let (client, fake, include) = session("legacy");
        let legacy = format!(
            "{HEADER}{}\n[[workspace]]\nname = \"dyn-b\"\nhome_output = \"OUT-1\"\n",
            r#"{"dyn-b":{"output":"OUT-1","title":"Kept"}}"#
        );
        fs::write(&include, legacy).unwrap();
        fake.world().reload();
        client.start_session().unwrap();
        assert!(fake.world().named("dyn-b").is_some());
        let listed = client.list_workspaces().unwrap();
        assert!(listed
            .iter()
            .any(|w| w.name.as_deref() == Some("dyn-b Kept")));

        switch(&client, "dyn-a", &[]).unwrap();
        let (owner, rules) = parse_include(&fs::read_to_string(&include).unwrap()).unwrap();
        assert_eq!(owner.as_deref(), Some("run-1"));
        assert_eq!(rules["dyn-b"].title.as_deref(), Some("Kept"));
    }

    #[test]
    fn an_edited_include_body_repairs_itself() {
        let (client, fake, include) = session("edited");
        switch(&client, "dyn-a Project", &[]).unwrap();
        let mut edited = fs::read_to_string(&include).unwrap();
        edited.push_str("\n# a stray edit\n");
        fs::write(&include, edited).unwrap();

        switch(&client, "dyn-b", &[]).unwrap();
        client
            .retitle_workspace("dyn-", WorkspaceSelector::Key('a'), Some("Renamed"))
            .unwrap();
        let contents = fs::read_to_string(&include).unwrap();
        assert!(!contents.contains("stray"), "{contents}");
        let pending = client.begin_delete("dyn-", 'b').unwrap();
        assert!(client.finish_delete("dyn-", 'b', &pending).unwrap());
        assert!(fake.world().named("dyn-b").is_none());
    }

    #[test]
    fn a_file_the_app_did_not_write_is_left_alone() {
        let (client, _, include) = session("foreign");
        let theirs = "[[workspace]]\nname = \"mine\"\n";
        fs::write(&include, theirs).unwrap();
        let error = switch(&client, "dyn-a", &[]).unwrap_err();
        assert!(format!("{error:#}").contains("left untouched"), "{error:#}");
        assert_eq!(fs::read_to_string(&include).unwrap(), theirs);
    }

    #[test]
    fn a_title_stays_out_of_the_native_name() {
        let (client, fake, _) = session("title");
        switch(&client, "dyn-a", &[]).unwrap();
        let key = client
            .retitle_workspace("dyn-", WorkspaceSelector::Focused, Some(" Renamed "))
            .unwrap();
        assert_eq!(key, 'a');
        assert!(fake.world().named("dyn-a").is_some());
        let listed = client.list_workspaces().unwrap();
        assert!(listed
            .iter()
            .any(|w| w.is_focused && w.name.as_deref() == Some("dyn-a Renamed")));
        // Clearing it leaves the bare name.
        client
            .retitle_workspace("dyn-", WorkspaceSelector::Key('a'), None)
            .unwrap();
        let listed = client.list_workspaces().unwrap();
        assert!(listed.iter().any(|w| w.name.as_deref() == Some("dyn-a")));
    }

    #[test]
    fn a_workspace_without_a_rule_cannot_be_retitled() {
        let (client, fake, _) = session("static");
        fake.world().add(Some("dyn-s"), "OUT-1", false);
        let error = client
            .retitle_workspace("dyn-", WorkspaceSelector::Key('s'), Some("x"))
            .unwrap_err();
        assert!(format!("{error:#}").contains("not app-owned"), "{error:#}");
    }

    #[test]
    fn a_workspace_moved_to_another_output_stays_there() {
        let (client, fake, include) = session("moved");
        switch(&client, "dyn-a", &[]).unwrap();
        fake.world().move_to_output("dyn-a", "OUT-2");
        // Creating another workspace reloads a changed include.
        switch(&client, "dyn-b", &[]).unwrap();
        assert_eq!(fake.world().named("dyn-a").unwrap().output, "OUT-2");
        let rules = rules_in(&include);
        assert_eq!(rules["dyn-a"].output, "OUT-2");
    }

    #[test]
    fn a_workspace_is_pulled_to_the_focused_output_for_good() {
        let (client, fake, include) = session("here");
        switch(&client, "dyn-a", &[]).unwrap();
        // Already there, or not there at all: nothing to do.
        client
            .move_workspace_to_focused_output("dyn-", 'a')
            .unwrap();
        client
            .move_workspace_to_focused_output("dyn-", 'q')
            .unwrap();
        assert_eq!(fake.world().named("dyn-a").unwrap().output, "OUT-1");

        fake.world().focus("OUT-2:2");
        client
            .move_workspace_to_focused_output("dyn-", 'a')
            .unwrap();
        assert_eq!(fake.world().named("dyn-a").unwrap().output, "OUT-2");
        assert_eq!(rules_in(&include)["dyn-a"].output, "OUT-2");
        assert_eq!(fake.world().focused().name, "dyn-a");
    }

    #[test]
    fn a_workspace_declared_elsewhere_moves_without_a_rule() {
        let (client, fake, include) = session("here-static");
        fake.world().add(Some("dyn-s"), "OUT-2", false);
        client
            .move_workspace_to_focused_output("dyn-", 's')
            .unwrap();
        assert_eq!(fake.world().named("dyn-s").unwrap().output, "OUT-1");
        assert_eq!(fs::read_to_string(&include).unwrap(), "");
    }

    #[test]
    fn a_workspace_on_no_output_does_not_hide_the_others() {
        let (client, fake, _) = session("unattached");
        fake.world().unattached.push("dyn-u".into());
        assert!(client.is_running());
        assert!(switch(&client, "dyn-a", &[]).unwrap());
        assert_eq!(client.list_workspaces().unwrap().len(), 3);
        assert!(delete(&client, 'a').unwrap());
    }

    #[test]
    fn a_rule_keeps_its_disconnected_output() {
        let (client, fake, include) = session("unplugged");
        switch(&client, "dyn-a", &[]).unwrap();
        fake.world().disconnect("OUT-1", "OUT-2");
        switch(&client, "dyn-b", &[]).unwrap();
        // The workspace returns to OUT-1 when it is plugged in again.
        let rules = rules_in(&include);
        assert_eq!(rules["dyn-a"].output, "OUT-1");
        assert_eq!(rules["dyn-b"].output, "OUT-2");
        assert_eq!(fake.world().named("dyn-a").unwrap().output, "OUT-2");
    }

    #[test]
    fn deleting_closes_the_windows_then_retires_the_workspace() {
        let (client, fake, include) = session("delete");
        switch_in(&client, "dyn-a Project", &[], Some("/home/u/app")).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        fake.world().open_window("dyn-a");
        fake.world().open_window("dyn-a");
        let kept = fake.world().open_window("dyn-b");

        let pending = client.begin_delete("dyn-", 'a').unwrap();
        assert_eq!(pending.name, "dyn-a Project");
        assert_eq!(pending.cwd.as_deref(), Some(Path::new("/home/u/app")));
        assert!(fake.world().named("dyn-a").unwrap().windows.is_empty());
        assert!(client.finish_delete("dyn-", 'a', &pending).unwrap());
        let world = fake.world();
        assert!(world.named("dyn-a").is_none());
        assert_eq!(world.named("dyn-b").unwrap().windows, [kept]);
        assert_eq!(rules_in(&include).keys().collect::<Vec<_>>(), ["dyn-b"]);
    }

    #[test]
    fn a_window_that_stays_open_keeps_the_workspace() {
        let (client, fake, include) = session("delete-refused");
        switch(&client, "dyn-a Project", &[]).unwrap();
        let window = fake.world().open_window("dyn-a");
        fake.world().stubborn.insert(window);

        let pending = client.begin_delete("dyn-", 'a').unwrap();
        let error = client.finish_delete("dyn-", 'a', &pending).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "1 window(s) did not close; 'dyn-a Project' keeps its name"
        );
        assert!(fake.world().named("dyn-a").is_some());
        assert!(rules_in(&include).contains_key("dyn-a"));
    }

    #[test]
    fn a_window_that_closes_by_itself_does_not_stop_a_delete() {
        let (client, fake, _) = session("delete-quits");
        switch(&client, "dyn-a", &[]).unwrap();
        for app in ["kitty", "editor", "editor"] {
            fake.world().open_app("dyn-a", app);
        }
        fake.world().quitting.insert("editor".into());
        assert!(delete(&client, 'a').unwrap());
        assert!(fake.world().named("dyn-a").is_none());
    }

    fn delete(client: &Client, ch: char) -> anyhow::Result<bool> {
        let pending = client.begin_delete("dyn-", ch)?;
        client.finish_delete("dyn-", ch, &pending)
    }

    #[test]
    fn deleting_the_focused_workspace_returns_to_the_previous_one() {
        let (client, fake, _) = session("delete-focused");
        for name in ["dyn-a", "dyn-b", "dyn-c"] {
            switch(&client, name, &[]).unwrap();
        }
        switch(&client, "dyn-a", &[]).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        assert!(delete(&client, 'b').unwrap());
        let world = fake.world();
        assert!(world.named("dyn-b").is_none());
        assert_eq!(world.focused().name, "dyn-a");
    }

    #[test]
    fn deleting_a_workspace_shown_on_another_output_keeps_the_focus() {
        let (client, fake, _) = session("delete-active");
        switch(&client, "dyn-a", &[]).unwrap();
        fake.world().focus("OUT-2:2");
        assert!(delete(&client, 'a').unwrap());
        let world = fake.world();
        assert!(world.named("dyn-a").is_none());
        assert_eq!(world.focused().id, "OUT-2:2");
    }

    #[test]
    fn deleting_on_another_output_pulls_no_workspace_here() {
        let (client, fake, _) = session("delete-pull");
        fake.world().focus("OUT-2:2");
        switch(&client, "dyn-c", &[]).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        fake.world().focus("OUT-1:1");
        fake.world().pull = true;
        assert!(delete(&client, 'b').unwrap());
        let world = fake.world();
        assert!(world.named("dyn-b").is_none());
        let previous = world.named("dyn-c").unwrap();
        assert_eq!(previous.output, "OUT-2");
        assert_eq!(world.active["OUT-2"], previous.id);
        assert_eq!(world.focused().id, "OUT-1:1");
    }

    #[test]
    fn a_workspace_held_by_a_pending_launch_counts_as_deleted() {
        let (client, fake, _) = session("lingering");
        switch(&client, "dyn-a", &[argv("true")]).unwrap();
        let reserve = |reserved| {
            let mut world = fake.world();
            let ws = world.workspaces.iter_mut().find(|w| w.name == "dyn-a");
            ws.unwrap().reserved = reserved;
        };
        reserve(true);
        assert!(delete(&client, 'a').unwrap());
        assert!(fake.world().named("dyn-a").is_some());
        assert!(!client.dynamic_workspace_exists("dyn-", 'a').unwrap());

        // The key creates it again where the user is now, programs included.
        fake.world().focus("OUT-2:2");
        assert!(switch(&client, "dyn-a", &[argv("kitty")]).unwrap());
        let world = fake.world();
        assert_eq!(world.focused().name, "dyn-a");
        assert_eq!(world.focused().output, "OUT-2");
        assert_eq!(world.spawned, ["exec 'true'", "exec 'kitty'"]);
    }

    /// dyn-a deleted before its program opened `late`, which brought it back
    /// without a rule; dyn-b has the focus.
    fn orphaned(label: &str) -> (Client, Arc<Fake>, PathBuf, String) {
        let (client, fake, include) = session(label);
        switch(&client, "dyn-a Project", &[argv("late")]).unwrap();
        fake.world()
            .workspaces
            .iter_mut()
            .find(|w| w.name == "dyn-a")
            .unwrap()
            .reserved = true;
        assert!(delete(&client, 'a').unwrap());
        switch(&client, "dyn-b", &[]).unwrap();
        let window = fake.world().open_app("dyn-a", "late");
        let mut world = fake.world();
        let ws = world.workspaces.iter_mut().find(|w| w.name == "dyn-a");
        ws.unwrap().reserved = false;
        drop(world);
        assert!(!rules_in(&include).contains_key("dyn-a"));
        (client, fake, include, window)
    }

    #[test]
    fn a_workspace_a_late_window_brought_back_can_be_deleted() {
        for focused in [false, true] {
            let (client, fake, include, _) = orphaned("late-delete");
            if focused {
                let id = fake.world().named("dyn-a").unwrap().id.clone();
                fake.world().focus(&id);
            }
            // Its hooks ran when it was deleted the first time.
            assert!(!delete(&client, 'a').unwrap());
            assert!(fake.world().named("dyn-a").is_none());
            assert_eq!(fake.world().focused().name, "dyn-b");
            assert_eq!(rules_in(&include).keys().collect::<Vec<_>>(), ["dyn-b"]);
        }
    }

    #[test]
    fn nothing_is_taken_for_a_leftover_under_a_runtime_override() {
        let (client, fake, _, window) = orphaned("late-override");
        fake.world().overridden = true;
        assert!(delete(&client, 'a').is_err());
        assert_eq!(fake.world().named("dyn-a").unwrap().windows, [window]);
    }

    #[test]
    fn a_late_window_that_stays_open_keeps_its_workspace() {
        let (client, fake, _, window) = orphaned("late-stubborn");
        fake.world().stubborn.insert(window);
        let error = delete(&client, 'a').unwrap_err();
        assert!(format!("{error:#}").contains("did not close"), "{error:#}");
        assert!(fake.world().named("dyn-a").is_some());
    }

    #[test]
    fn a_workspace_a_late_window_brought_back_gets_a_rule_again() {
        let (client, fake, include, window) = orphaned("late-switch");
        assert!(!switch(&client, "dyn-a", &[argv("late")]).unwrap());
        assert_eq!(fake.world().focused().name, "dyn-a");
        assert_eq!(fake.world().named("dyn-a").unwrap().windows, [window]);
        assert!(fake.world().named("dyn-a").unwrap().persistent);
        assert_eq!(fake.world().spawned.len(), 1, "the program is not started");
        assert!(rules_in(&include).contains_key("dyn-a"));
        assert!(delete(&client, 'a').unwrap());

        let (client, fake, include, _) = orphaned("late-rename");
        client
            .retitle_workspace("dyn-", WorkspaceSelector::Key('a'), Some("Back"))
            .unwrap();
        assert!(fake.world().named("dyn-a").unwrap().persistent);
        assert_eq!(fake.world().focused().name, "dyn-b");
        assert_eq!(rules_in(&include)["dyn-a"].title.as_deref(), Some("Back"));
    }

    #[test]
    fn switching_works_when_a_rule_cannot_be_given_back() {
        let (client, fake, include, _) = orphaned("late-unregistered");
        fake.world().registered = false;
        assert!(!switch(&client, "dyn-a", &[]).unwrap());
        assert_eq!(fake.world().focused().name, "dyn-a");
        assert!(!rules_in(&include).contains_key("dyn-a"));
    }

    #[test]
    fn a_workspace_the_user_declared_as_not_persistent_is_theirs() {
        let (client, fake, include) = session("own-ephemeral");
        fake.world().add(Some("dyn-s"), "OUT-1", false);
        {
            let mut world = fake.world();
            world.own_rules.push("dyn-s".into());
            let ws = world.workspaces.iter_mut().find(|w| w.name == "dyn-s");
            ws.unwrap().persistent = false;
            world.open_window("dyn-s");
        }
        let error = client.begin_delete("dyn-", 's').unwrap_err();
        assert!(format!("{error:#}").contains("not app-owned"), "{error:#}");
        let error = client
            .retitle_workspace("dyn-", WorkspaceSelector::Key('s'), Some("x"))
            .unwrap_err();
        assert!(format!("{error:#}").contains("not app-owned"), "{error:#}");
        assert!(!switch(&client, "dyn-s", &[]).unwrap());
        assert_eq!(fake.world().focused().windows.len(), 1);
        assert!(rules_in(&include).is_empty());
    }

    #[test]
    fn a_delete_someone_else_finished_reports_nothing_removed() {
        let (client, _, _) = session("delete-raced");
        switch(&client, "dyn-a", &[]).unwrap();
        let pending = client.begin_delete("dyn-", 'a').unwrap();
        assert!(client.retire("dyn-", 'a', None).unwrap());
        // So the caller runs no hooks a second time.
        assert!(!client.finish_delete("dyn-", 'a', &pending).unwrap());
    }

    fn clean_up(client: &Client) {
        let cleanup = CleanupConfig {
            prefix: "dyn-".into(),
            on_delete: vec!["notify-send gone".into()],
        };
        cleanup::pass(
            &mut &*client,
            &client.spares,
            &mut cleanup::Failures::default(),
            &cleanup,
            Duration::ZERO,
        )
        .unwrap();
    }

    #[test]
    fn cleanup_retires_empty_unfocused_app_owned_workspaces() {
        let (client, fake, include) = session("cleanup");
        for name in ["dyn-a Title", "dyn-b", "dyn-c"] {
            switch_in(&client, name, &[], Some("/home/u/app")).unwrap();
        }
        fake.world().open_window("dyn-b");
        // Declared in the user's own config, and shown on the other output.
        fake.world().add(Some("dyn-s"), "OUT-1", false);
        let shown = fake.world().add(Some("dyn-t"), "OUT-2", false);
        fake.world().active.insert("OUT-2".into(), shown);
        // Past the moment a new workspace is left alone to be filled.
        thread::sleep(FAST.settle);

        clean_up(&client);
        let world = fake.world();
        assert!(world.named("dyn-a").is_none(), "empty and unfocused");
        assert!(world.named("dyn-b").is_some(), "has a window");
        assert!(world.named("dyn-c").is_some(), "focused");
        assert!(world.named("dyn-s").is_some(), "not app-owned");
        assert_eq!(
            rules_in(&include).keys().collect::<Vec<_>>(),
            ["dyn-b", "dyn-c"]
        );
        // The hooks get the full name, title included, and the directory.
        assert_eq!(world.spawned.len(), 1);
        for var in ["'NDW_WORKSPACE_NAME=dyn-a Title'", "NDW_CWD=/home/u/app"] {
            assert!(world.spawned[0].contains(var), "{}", world.spawned[0]);
        }
    }

    #[test]
    fn cleanup_leaves_an_active_workspace_on_another_output() {
        let (client, fake, _) = session("cleanup-active");
        switch(&client, "dyn-a", &[]).unwrap();
        // Focus moves to the other output; dyn-a stays shown on its own.
        fake.world().focused_output = "OUT-2".into();
        thread::sleep(FAST.settle);
        clean_up(&client);
        assert!(fake.world().named("dyn-a").is_some());
    }

    #[test]
    fn cleanup_keeps_a_workspace_shown_since_it_was_listed() {
        let (client, fake, include) = session("cleanup-shown");
        switch(&client, "dyn-a", &[]).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        let listed = cleanup::Source::removable(&mut &client, "dyn-").unwrap();
        assert_eq!(listed.len(), 1);
        let remove = || cleanup::Source::remove(&mut &client, "dyn-", &listed[0]);

        switch(&client, "dyn-a", &[]).unwrap();
        assert!(!remove().unwrap());
        // Shown on an output without the focus counts as well.
        fake.world().focused_output = "OUT-2".into();
        assert!(!remove().unwrap());
        assert!(rules_in(&include).contains_key("dyn-a"));

        // Too late for the check, it still stays shown and gets its rule back.
        fake.world().focused_output = "OUT-1".into();
        switch(&client, "dyn-b", &[]).unwrap();
        let id = fake.world().named("dyn-a").unwrap().id.clone();
        fake.world().switch_on_reload = Some(id);
        assert!(remove().is_err());
        assert_eq!(fake.world().focused().name, "dyn-a");
        assert!(fake.world().named("dyn-a").unwrap().persistent);
        assert!(rules_in(&include).contains_key("dyn-a"));

        // A delete is asked for, so it removes the workspace it is run on.
        assert!(delete(&client, 'a').unwrap());
        assert!(fake.world().named("dyn-a").is_none());
    }

    #[test]
    fn cleanup_spares_starting_programs_and_the_overlay_origin() {
        let (client, fake, _) = session("cleanup-spared");
        switch(&client, "dyn-a", &[argv("kitty")]).unwrap();
        switch(&client, "dyn-b", &[]).unwrap();
        let origin = client.workspace_id_by_name("dyn-b").unwrap();
        client.spares.set_overlay_origin(Some(origin));
        // A hover preview moved focus to another workspace.
        fake.world().focus("OUT-1:1");
        thread::sleep(FAST.settle);

        clean_up(&client);
        assert!(fake.world().named("dyn-a").is_some(), "programs starting");
        assert!(fake.world().named("dyn-b").is_some(), "overlay origin");

        // Closing the overlay releases the origin and asks for another pass.
        client.spares.set_overlay_origin(None);
        assert!(client.spares.take_released());
        clean_up(&client);
        assert!(fake.world().named("dyn-a").is_some());
        assert!(fake.world().named("dyn-b").is_none());
    }

    #[test]
    fn only_app_owned_workspaces_are_deleted() {
        let (client, fake, _) = session("delete-static");
        fake.world().add(Some("dyn-s"), "OUT-1", false);
        let error = client.begin_delete("dyn-", 's').unwrap_err();
        assert!(format!("{error:#}").contains("not app-owned"), "{error:#}");
        let error = client.begin_delete("dyn-", 'q').unwrap_err();
        assert!(format!("{error:#}").contains("not found"), "{error:#}");
    }

    #[test]
    fn moving_a_window_creates_the_workspace_and_can_stay_behind() {
        let (client, fake, _) = session("move");
        switch(&client, "dyn-a", &[]).unwrap();
        let window = fake.world().open_window("dyn-a");
        assert!(client
            .move_window("dyn-", 'b', "dyn-b", None, false)
            .unwrap());
        let world = fake.world();
        assert_eq!(world.named("dyn-b").unwrap().windows, [window]);
        assert_eq!(world.focused().name, "dyn-a");
        let names: BTreeSet<&str> = world.rules.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, BTreeSet::from(["dyn-a", "dyn-b"]));
    }

    /// dyn-a with a window on OUT-1 and dyn-b with one on OUT-2, where the
    /// pointer is; the window on OUT-1 was focused last.
    fn pointer_on_the_other_output(label: &str) -> (Client, Arc<Fake>, String, String) {
        let (client, fake, _) = session(label);
        switch(&client, "dyn-a", &[]).unwrap();
        let left = fake.world().open_window("dyn-a");
        fake.world().focus("OUT-2:2");
        switch(&client, "dyn-b", &[]).unwrap();
        let right = fake.world().open_window("dyn-b");
        fake.world().promote(&left);
        (client, fake, left, right)
    }

    #[test]
    fn the_window_that_was_checked_is_the_one_moved() {
        let (client, fake, left, right) = pointer_on_the_other_output("move-checked");
        let captured = client.ids.lock().unwrap().id(true, &right);
        client
            .move_window("dyn-", 'c', "dyn-c", Some(captured), false)
            .unwrap();
        assert_eq!(fake.world().named("dyn-c").unwrap().windows, [right]);
        assert_eq!(fake.world().named("dyn-a").unwrap().windows, [left]);
    }

    #[test]
    fn a_scratchpad_takes_the_window_with_the_keyboard() {
        let (client, fake, left, right) = pointer_on_the_other_output("pad-checked");
        let mut world = fake.world();
        world.scratchpads.insert("git".into(), Default::default());
        world.keyboard = Some(left.clone());
        drop(world);
        client.move_window_to_scratchpad("git", None).unwrap();
        assert_eq!(
            fake.world().scratchpads["git"].1,
            std::slice::from_ref(&left)
        );
        assert_eq!(fake.world().named("dyn-b").unwrap().windows, [right]);

        // One that is in a scratchpad already leaves the workspace alone.
        fake.world().keyboard = Some(left);
        let error = client.move_window_to_scratchpad("git", None).unwrap_err();
        assert!(format!("{error:#}").contains("already in"), "{error:#}");
        assert_eq!(fake.world().named("dyn-b").unwrap().windows.len(), 1);
    }

    #[test]
    fn a_window_moves_to_a_key_whose_old_workspace_lingers_elsewhere() {
        let (client, fake, _) = session("move-lingering");
        switch(&client, "dyn-a", &[argv("true")]).unwrap();
        fake.world()
            .workspaces
            .iter_mut()
            .find(|w| w.name == "dyn-a")
            .unwrap()
            .reserved = true;
        delete(&client, 'a').unwrap();
        fake.world().focus("OUT-2:2");
        switch(&client, "dyn-b", &[]).unwrap();
        let window = fake.world().open_window("dyn-b");

        assert!(client
            .move_window("dyn-", 'a', "dyn-a", None, false)
            .unwrap());
        let world = fake.world();
        assert_eq!(world.named("dyn-a").unwrap().windows, [window]);
        assert_eq!(world.focused().name, "dyn-b", "does not follow");
    }

    #[test]
    fn moving_needs_a_focused_window_before_creating_anything() {
        let (client, fake, _) = session("move-none");
        assert!(client
            .move_window("dyn-", 'b', "dyn-b", None, true)
            .is_err());
        assert!(fake.world().named("dyn-b").is_none());
    }

    #[test]
    fn generated_include_keeps_title_out_of_native_name() {
        let rules = Rules::from([(
            "dyn-b".into(),
            Managed {
                output: "DP-2".into(),
                title: Some("A \"title\"\nwith punctuation".into()),
                cwd: None,
            },
        )]);
        let contents = render("run-1", &rules).unwrap();
        let toml: toml::Value = toml::from_str(&contents).unwrap();
        assert_eq!(toml["workspace"][0]["name"].as_str(), Some("dyn-b"));
        assert_eq!(toml["workspace"][0]["home_output"].as_str(), Some("DP-2"));
        let (owner, parsed) = parse_include(&contents).unwrap();
        assert_eq!(owner.as_deref(), Some("run-1"));
        assert_eq!(parsed["dyn-b"].title, rules["dyn-b"].title);
        // Only the header counts, so an edited body still parses.
        assert!(parse_include(&format!("{contents}\n# external edit")).is_ok());
        assert!(parse_include("[[workspace]]\nname='user-owned'").is_err());
        assert!(parse_include(&format!("{HEADER}not json\n")).is_err());
        let empty = render("run-1", &Rules::new()).unwrap();
        assert!(parse_include(&empty).unwrap().1.is_empty());
        // No `workspace = []`, which would wipe rules from other files.
        assert_eq!(empty.lines().count(), 1);
    }

    #[test]
    fn generated_include_keeps_the_cwd_across_a_reload() {
        let rules = Rules::from([(
            "dyn-b".into(),
            Managed {
                output: "DP-2".into(),
                title: None,
                cwd: Some("/home/u/my proj".into()),
            },
        )]);
        let contents = render("run-1", &rules).unwrap();
        let (_, parsed) = parse_include(&contents).unwrap();
        assert_eq!(
            parsed["dyn-b"].cwd.as_deref(),
            Some("/home/u/my proj"),
            "{contents}"
        );
        // Rewriting what was read back is a no-op, so retitling keeps the path.
        assert_eq!(render("run-1", &parsed).unwrap(), contents);
    }

    #[test]
    fn an_include_from_before_cwd_still_loads() {
        let old = format!(
            "{HEADER}{}\n[[workspace]]\nname = \"dyn-b\"\noutput = \"DP-2\"\n",
            r#"{"dyn-b":{"output":"DP-2","title":null}}"#
        );
        let (owner, rules) = parse_include(&old).unwrap();
        assert_eq!(owner, None);
        assert_eq!(rules["dyn-b"].cwd, None);
        assert_eq!(rules["dyn-b"].output, "DP-2");
    }

    #[test]
    fn a_workspace_without_cwd_renders_without_one() {
        let rules = Rules::from([(
            "dyn-b".into(),
            Managed {
                output: "DP-2".into(),
                title: None,
                cwd: None,
            },
        )]);
        let contents = render("run-1", &rules).unwrap();
        assert!(!contents.contains("cwd"), "{contents}");
        assert_eq!(parse_include(&contents).unwrap().1["dyn-b"].cwd, None);
    }

    #[test]
    fn a_shell_hands_arguments_on_unchanged() {
        let argv = ["printf", "%s|", "{a,b}", "~", "it's $HOME", "", "*", "a\nb"];
        let command = shell_command(&argv.map(str::to_owned));
        let output = std::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        assert_eq!(printed, "{a,b}|~|it's $HOME||*|a\nb|");

        // Only the program's own `~/` is a path to expand.
        let command = shell_command(&["~/bin/dev.sh", "~/src"].map(str::to_owned));
        assert!(!command.starts_with("exec '~"), "{command}");
        assert!(command.ends_with("/bin/dev.sh' '~/src'"), "{command}");
    }

    #[test]
    fn opaque_handles_distinguish_native_id_and_kind() {
        let mut ids = Ids::default();
        let id = ids.id(false, "DP-1:2");
        assert_eq!(ids.id(false, "DP-1:2"), id);
        assert_ne!(ids.id(true, "DP-1:2"), id);
        assert!(ids.matches(id, false, "DP-1:2"));
        assert!(!ids.matches(id, false, "DP-2:2"));
    }
}
