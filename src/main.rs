mod actions;
mod backend;
mod cleanup;
mod config;
mod events;
mod list;
mod niri;
mod notify;
mod programs;
mod state;
#[cfg(test)]
mod test_helpers;
mod ui;
mod umbriel;

use std::cell::RefCell;
use std::io::{self, IsTerminal, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};

use clap::{Parser, Subcommand};
use gio::{ApplicationCommandLine, ApplicationFlags, ApplicationHoldGuard};
use gtk4::gdk;
use gtk4::prelude::*;

/// D-Bus name owned by the running instance.
const APP_ID: &str = "dev.nickolaj.niri-dynamic-workspaces";

/// Debug builds and `NDW_APP_ID` take distinct ids so a locally built overlay
/// is never forwarded over D-Bus to an installed daemon.
fn application_id() -> String {
    if let Some(id) = std::env::var("NDW_APP_ID").ok().filter(|s| !s.is_empty()) {
        if gtk4::gio::Application::id_is_valid(&id) {
            return id;
        }
        eprintln!("warning: ignoring invalid NDW_APP_ID '{id}'");
    }

    if cfg!(debug_assertions) {
        format!("{APP_ID}.Devel")
    } else {
        APP_ID.to_string()
    }
}

/// A dynamic workspace switcher for Niri and experimental Umbriel.
///
/// Opens a fullscreen overlay showing workspace cards.
/// Press a key to interact with workspaces, Escape to close.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Path to config file [default: ~/.config/niri-dynamic-workspaces/config.toml]
    #[arg(short, long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,

    /// Select the Wayland compositor backend
    #[arg(long, value_enum, default_value = "auto", global = true)]
    compositor: backend::Choice,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Switch to or create a workspace [default]
    Switch {
        /// Workspace key (a-z, 0-9) — act directly without overlay
        #[arg(value_parser = parse_key_arg)]
        key: Option<char>,
        #[command(flatten)]
        create: CreateArgs,
        /// Open the overlay on what a new workspace still needs: its
        /// template's variables, or which template to use
        #[arg(long, requires = "key")]
        ask: bool,
        /// Move the workspace onto the focused monitor before switching to it
        #[arg(long, requires = "key")]
        here: bool,
    },
    /// Delete a workspace
    Delete {
        /// Workspace key (a-z, 0-9) — act directly without overlay
        #[arg(value_parser = parse_key_arg)]
        key: Option<char>,
    },
    /// Move the focused window to a workspace
    MoveWindow {
        /// Workspace key (a-z, 0-9) — act directly without overlay
        #[arg(value_parser = parse_key_arg)]
        key: Option<char>,
        /// Keep focus on the current workspace instead of following the window
        #[arg(long, requires = "key")]
        no_follow: bool,
    },
    /// Start as a background daemon (for spawn-at-startup)
    Daemon,
    /// Report config problems; exit non-zero if there are any
    Check,
    /// Print the local working directory of a dynamic workspace
    Cwd {
        /// Workspace key (a-z, 0-9) — default: the focused workspace
        #[arg(value_parser = parse_key_arg)]
        key: Option<char>,
    },
    /// List the dynamic and pinned workspaces: key and name, tab-separated
    List {
        /// Print a JSON array with more about each workspace
        #[arg(long)]
        json: bool,
    },
    /// Set or clear the title of a dynamic workspace
    Rename {
        /// Workspace key (a-z, 0-9), or `focused` for the focused workspace
        #[arg(value_name = "KEY|focused", value_parser = parse_selector)]
        target: backend::WorkspaceSelector,
        /// New title; omit it or pass "" to clear the title
        title: Option<String>,
    },
}

impl Command {
    /// The mode whose action this command takes on a key, without an overlay.
    const fn direct_mode(&self) -> Option<ui::Mode> {
        match self {
            Self::Switch { key: Some(_), .. } => Some(ui::Mode::Normal),
            Self::Delete { key: Some(_) } => Some(ui::Mode::Delete),
            Self::MoveWindow { key: Some(_), .. } => Some(ui::Mode::MoveWindow),
            _ => None,
        }
    }
}

/// How `switch KEY` creates the workspace when it does not exist yet.
#[derive(clap::Args, Clone, Default)]
struct CreateArgs {
    /// Template for a new workspace
    #[arg(long, value_name = "NAME", requires = "key")]
    template: Option<String>,
    /// Template variable value; repeat for each variable
    #[arg(
        long = "var",
        value_name = "NAME=VALUE",
        value_parser = parse_var,
        requires = "key"
    )]
    vars: Vec<(String, String)>,
    /// Title for a new workspace, overriding the template's ("" for none)
    #[arg(long, value_name = "TITLE", requires = "key")]
    title: Option<String>,
}

impl CreateArgs {
    fn is_set(&self) -> bool {
        self.template.is_some() || !self.vars.is_empty() || self.title.is_some()
    }
}

/// Parse `NAME=VALUE`; the value may be empty or contain `=`.
fn parse_var(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
        _ => Err("must be NAME=VALUE".to_string()),
    }
}

/// Flags that change what a direct action does.
#[derive(Default)]
struct DirectOptions {
    create: CreateArgs,
    /// `switch --ask`
    ask: bool,
    /// `switch --here`
    here: bool,
    /// `move-window --no-follow`
    no_follow: bool,
}

impl DirectOptions {
    fn of(command: Option<&Command>) -> Self {
        match command {
            Some(Command::Switch {
                create, ask, here, ..
            }) => Self {
                create: create.clone(),
                ask: *ask,
                here: *here,
                ..Self::default()
            },
            Some(Command::MoveWindow { no_follow, .. }) => Self {
                no_follow: *no_follow,
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

/// Parse a workspace key argument, so a bad key fails in the caller's own pre-parse.
fn parse_key_arg(s: &str) -> Result<char, String> {
    config::parse_workspace_char(s).ok_or_else(|| "must be a single key, a-z or 0-9".to_string())
}

/// Parse a workspace key, or `focused`.
fn parse_selector(s: &str) -> Result<backend::WorkspaceSelector, String> {
    if s == "focused" {
        return Ok(backend::WorkspaceSelector::Focused);
    }
    parse_key_arg(s)
        .map(backend::WorkspaceSelector::Key)
        .map_err(|_| "must be `focused` or a single key, a-z or 0-9".to_string())
}

/// Resolve a relative `path` against `cwd`, the invoking process's directory.
fn absolutize(path: PathBuf, cwd: Option<&Path>) -> PathBuf {
    match cwd {
        Some(cwd) if path.is_relative() => cwd.join(path),
        _ => path,
    }
}

/// Print a line on the invoking process's stderr, also when a daemon handles the call.
fn report(cmdline: &ApplicationCommandLine, msg: &str) {
    cmdline.printerr_literal(&format!("{msg}\n"));
}

/// Exit status for a local invocation that failed, which GIO may not return.
static LATE_EXIT_STATUS: AtomicU8 = AtomicU8::new(0);

/// Report a failure, also from an async completion after the command-line handler returned.
///
/// The completion must hold a clone of `cmdline`: a forwarded caller waits
/// for its last reference to drop, so it still gets the message and status.
/// GIO reads a local invocation's status as soon as the handler returns, and
/// drops it when the application is still held, so `main` exits with it instead.
fn fail(cmdline: &ApplicationCommandLine, msg: &str) {
    report(cmdline, msg);
    cmdline.set_exit_code(glib::ExitCode::FAILURE);
    if !cmdline.is_remote() {
        LATE_EXIT_STATUS.store(1, Ordering::Relaxed);
    }
}

/// Set among the options of a call whose process has no terminal. Only the
/// caller can tell, and a daemon may be the one handling the call.
const NO_TERMINAL: &str = "no-terminal";

/// Whether someone may be reading what this process prints. Not judged by
/// stdin: a keybind's process can inherit the compositor's own terminal there.
fn has_terminal() -> bool {
    io::stdout().is_terminal() || io::stderr().is_terminal()
}

/// Add [`NO_TERMINAL`] to this call's options if it applies, and have GIO go
/// on to the command line.
fn tell_no_terminal(options: &glib::VariantDict) -> ControlFlow<glib::ExitCode> {
    if !has_terminal() {
        options.insert(NO_TERMINAL, true);
    }
    ControlFlow::Continue(())
}

/// Show the failure of a direct action as a notification when its caller has
/// no terminal to read the error in.
fn notify_unattended(
    app: &gtk4::Application,
    cmdline: &ApplicationCommandLine,
    mode: ui::Mode,
    error: &anyhow::Error,
) {
    if cmdline.options_dict().contains(NO_TERMINAL) {
        notify::send_held(app, mode.failure_title(), &format!("{error:#}"));
    }
}

/// [`notify_unattended`] for a failure before there is an application.
fn notify_before_start(command: Option<&Command>, error: &anyhow::Error) {
    let Some(mode) = command.and_then(Command::direct_mode) else {
        return;
    };
    if !has_terminal() {
        let body = format!("{error:#}");
        glib::MainContext::default().block_on(notify::send(mode.failure_title(), &body));
    }
}

/// Load the config at `path` (or the default location), send each problem
/// to `report`, and return the exit status: 1 if there were any.
///
/// Needs no display or bus, so it can run in a build sandbox. Programs are
/// only looked for in a compositor's session: a sandbox has none of them.
fn check_config(path: Option<&Path>, report: impl Fn(&str), out: impl Fn(&str)) -> u8 {
    let cfg = config::load_config(path);
    for d in &cfg.diagnostics {
        report(&d.to_string());
    }
    if in_session() {
        for note in missing_program_notes(&cfg, programs::is_missing) {
            report(&note);
        }
    }
    if !cfg.diagnostics.is_empty() {
        return 1;
    }
    match config::config_path(path) {
        Some(file) if file.exists() => out(&format!("{}: no problems found", file.display())),
        Some(file) => out(&format!(
            "no config file at {}, defaults apply",
            file.display()
        )),
        // load_config has reported the missing config directory.
        None => {}
    }
    0
}

fn in_session() -> bool {
    ["NIRI_SOCKET", "UMBRIEL_SOCKET"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|socket| !socket.is_empty()))
}

/// A note for each configured program that `is_missing`. Not a config
/// problem: it may be installed later, or on the compositor's `PATH` only.
fn missing_program_notes(
    cfg: &config::ResolvedConfig,
    is_missing: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut missing = cfg.executables();
    missing.retain(|(_, program)| is_missing(program));
    missing.dedup();
    missing
        .iter()
        .map(|(table, program)| format!("note: {table}: program '{program}' was not found"))
        .collect()
}

/// Set or clear the title of the `target` workspace, send each message to
/// `report`, and return the exit status.
///
/// Only IPC, so it runs before GTK starts and needs no D-Bus.
fn run_rename(
    path: Option<&Path>,
    target: backend::WorkspaceSelector,
    title: Option<&str>,
    report: impl Fn(&str),
) -> u8 {
    let cfg = config::load_config(path);
    for d in &cfg.diagnostics {
        report(&d.to_string());
    }
    if let backend::WorkspaceSelector::Key(ch) = target {
        if let Some(pad) = cfg.scratchpads.get(&ch) {
            report(&format!(
                "error: key '{ch}' toggles scratchpad '{pad}', which has no title"
            ));
            return 1;
        }
        if let Some(pinned) = cfg.static_workspaces.get(&ch) {
            report(&format!(
                "error: key '{ch}' is pinned to static workspace '{pinned}'; \
                 rename it in your compositor config"
            ));
            return 1;
        }
    }
    match backend::current().retitle_workspace(&cfg.workspace_prefix, target, title) {
        Ok(ch) => {
            let titled = title.is_some_and(|t| !t.trim().is_empty());
            if let Some(name) = cfg.workspace_names.get(&ch).filter(|_| titled) {
                report(&format!(
                    "note: the card for '{ch}' shows its configured name '{name}', not the title"
                ));
            }
            0
        }
        Err(e) => {
            report(&format!("error: {e:#}"));
            1
        }
    }
}

/// Run `cwd`: print the workspace's local directory. On any failure it prints
/// nothing on stdout and exits non-zero, so a caller can fall back.
///
/// IPC and the state file only, so it runs before GTK starts: it opens no
/// overlay and does not change focus.
fn run_cwd(path: Option<&Path>, key: Option<char>) -> u8 {
    let cfg = config::load_config(path);
    // An error, not a `None`, so the caller's fallback runs for both.
    let result = backend::workspace_cwd(&cfg.workspace_prefix, key).and_then(|cwd| {
        cwd.ok_or_else(|| anyhow::anyhow!("no local working directory for this workspace"))
    });
    match result {
        Ok(cwd) => {
            println!("{}", cwd.display());
            0
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

/// Run `list`. Like [`run_cwd`] it only reads, before GTK starts.
fn run_list(path: Option<&Path>, json: bool) -> u8 {
    let cfg = config::load_config(path);
    let printed = list::render(backend::current(), &cfg, json)
        .and_then(|text| Ok(io::stdout().write_all(text.as_bytes())?));
    match printed {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

fn act_on_scratchpad(
    mode: ui::Mode,
    ch: char,
    pad: &str,
    create: &CreateArgs,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !create.is_set(),
        "--template, --var and --title create dynamic workspaces, \
         and key '{ch}' toggles scratchpad '{pad}'"
    );
    match mode {
        ui::Mode::Normal => backend::current().toggle_scratchpad(pad),
        ui::Mode::MoveWindow => backend::current().move_window_to_scratchpad(pad, None),
        ui::Mode::Delete => {
            anyhow::bail!("key '{ch}' toggles scratchpad '{pad}', which cannot be deleted")
        }
    }
}

/// `switch KEY` for a dynamic workspace.
fn switch_dynamic(
    app: &gtk4::Application,
    cmdline: &ApplicationCommandLine,
    cfg: config::ResolvedConfig,
    ch: char,
    options: &DirectOptions,
) -> anyhow::Result<()> {
    let create = &options.create;
    let prefix = &cfg.workspace_prefix;
    if options.here {
        backend::current().move_workspace_to_focused_output(prefix, ch)?;
    }
    // An existing workspace needs no template variables and asks nothing;
    // checked only then, so a plain switch keeps its IPC sequence.
    let needs_lookup = options.ask || create.is_set() || cfg.template_for(ch).is_some();
    if needs_lookup && backend::current().dynamic_workspace_exists(prefix, ch)? {
        let ws_name = config::workspace_name(prefix, ch);
        if create.is_set() {
            report(
                cmdline,
                &format!(
                    "note: {ws_name} exists; --template, --var and --title only \
                     apply when it is created"
                ),
            );
        }
        let request = actions::CreateRequest {
            ws_name,
            ..Default::default()
        };
        return actions::switch_workspace(app, &cfg, ch, &request);
    }
    let template = create.template.as_deref();
    if options.ask {
        if let Some(question) = actions::open_question(&cfg, ch, template, &create.vars)? {
            let title = create.title.clone();
            let view = ui::View::Ask(Box::new(ui::Ask {
                ch,
                question,
                title,
            }));
            if !close_overlay(app, &view) {
                ui::build_ui(app, &Rc::new(cfg), &view);
            }
            return Ok(());
        }
    }
    let title = create.title.as_deref();
    let request = actions::resolve_create_request(&cfg, ch, template, &create.vars, title)?;
    actions::switch_workspace(app, &cfg, ch, &request)
}

fn handle_direct_action(
    app: &gtk4::Application,
    cmdline: &ApplicationCommandLine,
    cli: &Cli,
    mode: ui::Mode,
    ch: char,
    options: &DirectOptions,
) -> anyhow::Result<()> {
    let cfg = config::load_config(cli.config.as_deref());
    for d in &cfg.diagnostics {
        report(cmdline, &d.to_string());
    }
    let create = &options.create;

    if let Some(pad) = cfg.scratchpads.get(&ch) {
        return act_on_scratchpad(mode, ch, pad, create);
    }

    // Statically mapped key: act on the pinned workspace directly.
    if let Some(target) = cfg.static_workspaces.get(&ch) {
        anyhow::ensure!(
            !create.is_set(),
            "--template, --var and --title create dynamic workspaces, \
             and key '{ch}' is pinned to static workspace '{target}'"
        );
        if options.here {
            report(
                cmdline,
                &format!("note: --here leaves pinned workspace '{target}' on its own output"),
            );
        }
        // Resolved first: niri ignores an action on a missing workspace.
        return match mode {
            ui::Mode::Normal => backend::current()
                .workspace_id_by_name(target)
                .and_then(|id| backend::current().focus_workspace_by_id(id)),
            ui::Mode::MoveWindow => {
                backend::current()
                    .workspace_id_by_name(target)
                    .and_then(|id| {
                        backend::current().move_window_to_workspace_by_id(
                            id,
                            None,
                            !options.no_follow,
                        )
                    })
            }
            ui::Mode::Delete => anyhow::bail!(
                "key '{ch}' is pinned to static workspace '{target}', which cannot be deleted"
            ),
        };
    }

    let ws_name = config::workspace_name(&cfg.workspace_prefix, ch);
    match mode {
        ui::Mode::Normal => switch_dynamic(app, cmdline, cfg, ch, options),
        ui::Mode::Delete => {
            let (app_ref, cmdline) = (app.clone(), cmdline.clone());
            actions::delete_workspace(app, &cfg, ch, move |result| {
                if let Err(e) = result {
                    fail(&cmdline, &format!("error: {e:#}"));
                    notify_unattended(&app_ref, &cmdline, mode, &e);
                }
            })
        }
        ui::Mode::MoveWindow => actions::move_window(&cfg, ch, &ws_name, None, !options.no_follow),
    }
}

/// Close the open overlay, if any; returns whether it showed `view`, which
/// the same command then closes instead of opening again.
fn close_overlay(app: &gtk4::Application, view: &ui::View) -> bool {
    let Some(window) = app.active_window() else {
        return false;
    };
    let same = view.is_shown_in(&window);
    window.close();
    same
}

fn handle_overlay(
    app: &gtk4::Application,
    cmdline: &ApplicationCommandLine,
    cli: &Cli,
    mode: ui::Mode,
) {
    let view = ui::View::Grid(mode);
    if close_overlay(app, &view) {
        return;
    }

    let cfg = Rc::new(config::load_config(cli.config.as_deref()));
    for d in &cfg.diagnostics {
        report(cmdline, &d.to_string());
    }
    ui::build_ui(app, &cfg, &view);
}

/// Run the commands that use IPC only and need no GTK; `None` for the others.
fn run_ipc_only(cli: &Cli) -> Option<u8> {
    let config = cli.config.as_deref();
    match cli.command {
        Some(Command::Rename { target, ref title }) => {
            let report = |msg: &str| eprintln!("{msg}");
            Some(run_rename(config, target, title.as_deref(), report))
        }
        Some(Command::Cwd { key }) => Some(run_cwd(config, key)),
        Some(Command::List { json }) => Some(run_list(config, json)),
        _ => None,
    }
}

fn main() -> glib::ExitCode {
    // Pre-parse so --help / --version and bad arguments are handled in the
    // caller before GTK starts (important when a daemon is already running).
    let cli = Cli::try_parse().unwrap_or_else(|e| e.exit());
    // Config validation does not need a running compositor, GTK, or D-Bus.
    if matches!(cli.command, Some(Command::Check)) {
        return check_config(
            cli.config.as_deref(),
            |msg| eprintln!("{msg}"),
            |msg| println!("{msg}"),
        )
        .into();
    }
    let mut app_id = application_id();
    if let Err(e) = backend::select(cli.compositor, &mut app_id) {
        eprintln!("error: {e:#}");
        notify_before_start(cli.command.as_ref(), &e);
        return glib::ExitCode::FAILURE;
    }
    if let Some(status) = run_ipc_only(&cli) {
        return status.into();
    }

    let app = gtk4::Application::builder()
        .application_id(app_id)
        .flags(ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    app.connect_startup(|_| {
        ui::install_base_styles(&gdk::Display::default().expect("Could not get default display"));
    });

    app.connect_handle_local_options(|_, options| tell_no_terminal(options));

    let hold_guard: RefCell<Option<ApplicationHoldGuard>> = RefCell::default();

    // The return value is the caller's exit status, forwarded ones included.
    app.connect_command_line(move |app, cmdline| {
        let mut cli = match Cli::try_parse_from(cmdline.arguments()) {
            Ok(c) => c,
            Err(e) => {
                let text = e.render().to_string();
                if e.use_stderr() {
                    cmdline.printerr_literal(&text);
                } else {
                    cmdline.print_literal(&text);
                }
                return u8::try_from(e.exit_code()).map_or(glib::ExitCode::FAILURE, Into::into);
            }
        };
        cli.config = cli
            .config
            .map(|path| absolutize(path, cmdline.cwd().as_deref()));

        let (mode, key) = match cli.command {
            // main() runs these before GTK starts; only here for exhaustiveness.
            Some(Command::Cwd { key }) => return run_cwd(cli.config.as_deref(), key).into(),
            Some(Command::List { json }) => return run_list(cli.config.as_deref(), json).into(),
            Some(Command::Check) => {
                return check_config(
                    cli.config.as_deref(),
                    |msg| report(cmdline, msg),
                    |msg| cmdline.print_literal(&format!("{msg}\n")),
                )
                .into();
            }
            Some(Command::Rename { target, ref title }) => {
                return run_rename(cli.config.as_deref(), target, title.as_deref(), |msg| {
                    report(cmdline, msg);
                })
                .into();
            }
            Some(Command::Daemon) => {
                if hold_guard.borrow().is_some() {
                    return glib::ExitCode::SUCCESS;
                }
                // Always spawn: the source re-reads the config on change, so
                // auto_delete_empty and on_delete change without a daemon
                // restart.
                let mut cleanup_source = config::cleanup_source(cli.config.as_deref());
                std::thread::Builder::new()
                    .name("cleanup".into())
                    .spawn(move || backend::current().run_cleanup(&mut cleanup_source))
                    .ok();
                *hold_guard.borrow_mut() = Some(app.hold());
                return glib::ExitCode::SUCCESS;
            }
            None => (ui::Mode::Normal, None),
            Some(Command::Switch { key, .. }) => (ui::Mode::Normal, key),
            Some(Command::Delete { key }) => (ui::Mode::Delete, key),
            Some(Command::MoveWindow { key, .. }) => (ui::Mode::MoveWindow, key),
        };
        if let Some(ch) = key {
            let options = DirectOptions::of(cli.command.as_ref());
            return match handle_direct_action(app, cmdline, &cli, mode, ch, &options) {
                Ok(()) => glib::ExitCode::SUCCESS,
                Err(e) => {
                    fail(cmdline, &format!("error: {e:#}"));
                    notify_unattended(app, cmdline, mode, &e);
                    glib::ExitCode::FAILURE
                }
            };
        }

        handle_overlay(app, cmdline, &cli, mode);
        glib::ExitCode::SUCCESS
    });

    let status = app.run();
    // See fail: only main can return a held local invocation's failure.
    if status == glib::ExitCode::SUCCESS {
        LATE_EXIT_STATUS.load(Ordering::Relaxed).into()
    } else {
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolutize_relative_uses_caller_cwd() {
        assert_eq!(
            absolutize("cfg.toml".into(), Some(Path::new("/home/u"))),
            PathBuf::from("/home/u/cfg.toml")
        );
    }

    #[test]
    fn absolutize_keeps_absolute() {
        assert_eq!(
            absolutize("/etc/cfg.toml".into(), Some(Path::new("/home/u"))),
            PathBuf::from("/etc/cfg.toml")
        );
    }

    #[test]
    fn absolutize_without_cwd_is_unchanged() {
        assert_eq!(
            absolutize("cfg.toml".into(), None),
            PathBuf::from("cfg.toml")
        );
    }

    #[test]
    fn cli_rejects_invalid_key() {
        let Err(e) = Cli::try_parse_from(["ndw", "switch", "Q"]) else {
            panic!("an uppercase key must not parse");
        };
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("invalid value 'Q'"), "{e}");

        let cli = Cli::try_parse_from(["ndw", "switch", "a"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Switch { key: Some('a'), .. })
        ));
    }

    #[test]
    fn cli_switch_collects_repeated_vars() {
        let cli = Cli::try_parse_from([
            "ndw",
            "switch",
            "p",
            "--template",
            "dev",
            "--var",
            "project=my proj",
            "--var",
            "query=a=b",
            "--var",
            "empty=",
            "--title",
            "",
        ])
        .unwrap();
        let Some(Command::Switch { create, .. }) = cli.command else {
            panic!("not a switch");
        };
        assert_eq!(create.template.as_deref(), Some("dev"));
        assert_eq!(
            create.vars,
            [
                ("project".to_string(), "my proj".to_string()),
                ("query".to_string(), "a=b".to_string()),
                ("empty".to_string(), String::new()),
            ]
        );
        assert_eq!(create.title.as_deref(), Some(""));
        assert!(create.is_set());
    }

    #[test]
    fn cli_var_requires_equals_sign() {
        for var in ["project", "=value"] {
            let Err(e) = Cli::try_parse_from(["ndw", "switch", "p", "--var", var]) else {
                panic!("--var {var} must not parse");
            };
            assert!(e.to_string().contains("NAME=VALUE"), "{e}");
        }
    }

    #[test]
    fn cli_create_flags_require_key() {
        for flag in [
            &["--template", "dev"][..],
            &["--var", "a=b"],
            &["--title", "Notes"],
            &["--ask"],
        ] {
            let args = ["ndw", "switch"].iter().chain(flag);
            let Err(e) = Cli::try_parse_from(args) else {
                panic!("{flag:?} without a key must not parse");
            };
            assert_eq!(e.exit_code(), 2, "{flag:?}");
        }
        let cli = Cli::try_parse_from(["ndw", "switch", "a"]).unwrap();
        let Some(Command::Switch { create, .. }) = cli.command else {
            panic!("not a switch");
        };
        assert!(!create.is_set());
    }

    #[test]
    fn cli_here_requires_key() {
        let Err(e) = Cli::try_parse_from(["ndw", "switch", "--here"]) else {
            panic!("--here without a key must not parse");
        };
        assert_eq!(e.exit_code(), 2);
        let cli = Cli::try_parse_from(["ndw", "switch", "a", "--here"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Switch {
                key: Some('a'),
                here: true,
                ..
            })
        ));
    }

    #[test]
    fn cli_ask_parses_next_to_the_create_flags() {
        let args = ["ndw", "switch", "p", "--ask", "--template", "dev"];
        let cli = Cli::try_parse_from(args).unwrap();
        let options = DirectOptions::of(cli.command.as_ref());
        assert!(options.ask);
        assert_eq!(options.create.template.as_deref(), Some("dev"));
        // On its own it creates nothing different, so a pinned key takes it.
        let cli = Cli::try_parse_from(["ndw", "switch", "p", "--ask"]).unwrap();
        assert!(!DirectOptions::of(cli.command.as_ref()).create.is_set());
    }

    #[test]
    fn cli_no_follow_parses() {
        let cli = Cli::try_parse_from(["ndw", "move-window", "b", "--no-follow"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::MoveWindow {
                key: Some('b'),
                no_follow: true,
            })
        ));
        let cli = Cli::try_parse_from(["ndw", "move-window", "b"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::MoveWindow {
                no_follow: false,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["ndw", "move-window", "--no-follow"]).is_err());
    }

    /// Run `check_config` on `path`: its status, and what it reported and printed.
    fn run_check(path: &Path) -> (u8, Vec<String>, Vec<String>) {
        let (reported, printed) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let status = check_config(
            Some(path),
            |msg| reported.borrow_mut().push(msg.to_string()),
            |msg| printed.borrow_mut().push(msg.to_string()),
        );
        (status, reported.into_inner(), printed.into_inner())
    }

    #[test]
    fn missing_programs_are_noted_once_per_table() {
        let (cfg, _) = config::resolve_toml(
            r#"
[general]
default_programs = ["foot"]
[workspace.a]
programs = ["typo one", "typo two", "foot"]
[workspace.b]
programs = ["typo"]
"#,
        );
        assert_eq!(
            missing_program_notes(&cfg, |program| program == "typo"),
            [
                "note: [workspace.a]: program 'typo' was not found",
                "note: [workspace.b]: program 'typo' was not found",
            ]
        );
    }

    #[test]
    fn check_config_exit_status_follows_diagnostics() {
        let path = std::env::temp_dir().join(format!("ndw-check-test-{}.toml", std::process::id()));
        let check = |contents: &str| {
            std::fs::write(&path, contents).unwrap();
            run_check(&path)
        };

        let (status, reported, printed) = check("[general]\nworkspace_prefix = \"ws-\"\n");
        assert_eq!((status, reported.len()), (0, 0));
        assert!(printed[0].ends_with("no problems found"), "{printed:?}");

        let (status, reported, printed) = check("[general\n");
        assert_eq!((status, printed.len()), (1, 0));
        assert!(reported[0].starts_with("config error:"), "{reported:?}");

        let (status, reported, _) = check("[general]\nlayout = \"workman\"\n");
        assert_eq!(status, 1);
        assert!(reported[0].starts_with("config warning:"), "{reported:?}");

        std::fs::remove_file(&path).unwrap();
        let (status, reported, _) = run_check(&path);
        assert_eq!(status, 1, "a missing --config file is an error");
        assert!(reported[0].starts_with("config error:"), "{reported:?}");
    }

    #[test]
    fn only_commands_with_a_key_are_direct() {
        let mode = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["ndw"], args].concat()).unwrap();
            cli.command.as_ref().and_then(Command::direct_mode)
        };
        assert_eq!(mode(&["switch", "a"]), Some(ui::Mode::Normal));
        assert_eq!(mode(&["delete", "a"]), Some(ui::Mode::Delete));
        assert_eq!(mode(&["move-window", "a"]), Some(ui::Mode::MoveWindow));
        for args in [
            &["switch"][..],
            &["delete"],
            &["cwd", "a"],
            &["daemon"],
            &[],
        ] {
            assert_eq!(mode(args), None, "{args:?}");
        }
    }

    #[test]
    fn cli_debug_assert() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn cli_parses_cwd_with_and_without_a_key() {
        let cli = Cli::try_parse_from(["ndw", "cwd"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Cwd { key: None })));
        let cli = Cli::try_parse_from(["ndw", "cwd", "a"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Cwd { key: Some('a') })));
        for args in [&["ndw", "cwd", "Q"][..], &["ndw", "cwd", "a", "b"]] {
            let Err(e) = Cli::try_parse_from(args) else {
                panic!("{args:?} must not parse");
            };
            assert_eq!(e.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn cli_parses_list() {
        for (args, expected) in [
            (&["ndw", "list"][..], false),
            (&["ndw", "list", "--json"], true),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command, Some(Command::List { json }) if json == expected));
        }
        assert!(Cli::try_parse_from(["ndw", "list", "a"]).is_err());
    }

    #[test]
    fn cli_parses_rename_key_and_title() {
        let cli = Cli::try_parse_from(["ndw", "rename", "a", "My title"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Rename {
                target: backend::WorkspaceSelector::Key('a'),
                title: Some(ref t),
            }) if t == "My title"
        ));
    }

    #[test]
    fn cli_parses_rename_focused_without_title() {
        let cli = Cli::try_parse_from(["ndw", "rename", "focused"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Rename {
                target: backend::WorkspaceSelector::Focused,
                title: None,
            })
        ));
    }

    #[test]
    fn cli_rejects_rename_bad_target() {
        for args in [
            &["ndw", "rename", "Q", "x"][..],
            &["ndw", "rename", "--focused", "x"],
            &["ndw", "rename"],
        ] {
            let Err(e) = Cli::try_parse_from(args) else {
                panic!("{args:?} must not parse");
            };
            assert_eq!(e.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn cli_config_is_global() {
        let cli = Cli::try_parse_from(["ndw", "check", "--config", "x.toml"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Check)));
        assert_eq!(cli.config, Some(PathBuf::from("x.toml")));
    }

    #[test]
    fn fail_records_a_local_failure() {
        let cmdline: ApplicationCommandLine = glib::Object::builder()
            .property("arguments", vec![b"ndw\0".to_vec()].to_variant())
            .build();
        assert!(!cmdline.is_remote());
        fail(&cmdline, "error: late");
        assert_eq!(cmdline.exit_code(), glib::ExitCode::FAILURE);
        assert_eq!(LATE_EXIT_STATUS.load(Ordering::Relaxed), 1);
    }
}
