//! Programs and hooks, as every compositor launches them: which window
//! belongs to which program, which program is not installed, and the command
//! that runs the hooks.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::hash::Hash;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::config::expand_tilde;

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether a dot-separated segment of `app_id` is `exe`, ignoring case.
fn app_id_matches(app_id: &str, exe: &str) -> bool {
    app_id
        .split('.')
        .any(|segment| segment.eq_ignore_ascii_case(exe))
}

/// Whether a command word names the window's app: its basename is a segment
/// of the app id (`firefox`, `org.mozilla.firefox`) or the whole of it
/// (`com.slack.Slack`).
fn word_matches(app_id: &str, word: &str) -> bool {
    // `code ~/dev/` has an empty basename, which would match an empty app id.
    let name = basename(word);
    !name.is_empty() && (app_id_matches(app_id, name) || app_id.eq_ignore_ascii_case(name))
}

/// Whether a word after the first names the window's app, as with the
/// program a wrapper starts: `flatpak run com.slack.Slack`, `uwsm app --
/// kitty`, `env FOO=1 foot`, `sh -c '...; exec foot'`.
fn later_word_matches(command: &[String], app_id: &str) -> bool {
    command
        .iter()
        .skip(1)
        .flat_map(|arg| arg.split_whitespace())
        .any(|word| word_matches(app_id, word))
}

/// Pair each command with a distinct window by app id, in command order;
/// `None` where no window matches.
///
/// Every executable is matched before any later word, so a direct `kitty`
/// keeps its window from a `uwsm app -- kitty`.
pub fn match_apps<'a, Id>(
    commands: &[Vec<String>],
    windows: impl Iterator<Item = (Id, &'a str)>,
) -> Vec<Option<Id>> {
    let mut unclaimed: Vec<(Id, &str)> = windows.collect();
    let mut claim = |matches: &dyn Fn(&str) -> bool| {
        let i = unclaimed.iter().position(|(_, app_id)| matches(app_id))?;
        Some(unclaimed.remove(i).0)
    };

    let mut slots: Vec<Option<Id>> = commands
        .iter()
        .map(|command| {
            let program = command.first()?;
            claim(&|app_id| word_matches(app_id, program))
        })
        .collect();
    for (slot, command) in slots.iter_mut().zip(commands) {
        if slot.is_none() {
            *slot = claim(&|app_id| later_word_matches(command, app_id));
        }
    }
    slots
}

/// Whether `program`, the first word of a command, names no executable, as far
/// as this process can tell: the compositor that runs it may have another `PATH`.
pub fn is_missing(program: &str) -> bool {
    is_missing_from(program, std::env::var_os("PATH").as_deref())
}

fn is_missing_from(program: &str, path: Option<&OsStr>) -> bool {
    let program = expand_tilde(program);
    if program.contains('/') {
        // Any other path depends on the compositor's working directory.
        return program.starts_with('/') && !is_executable(Path::new(&program));
    }
    path.is_some_and(|path| {
        !std::env::split_paths(path).any(|dir| is_executable(&dir.join(&program)))
    })
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// What opened on a new workspace while its programs were watched.
pub struct Openings<Id> {
    /// Indices of the commands that had a window.
    opened: HashSet<usize>,
    seen: HashSet<Id>,
    claimed: HashSet<Id>,
}

impl<Id: Clone + Eq + Hash> Openings<Id> {
    pub fn new() -> Self {
        Self {
            opened: HashSet::new(),
            seen: HashSet::new(),
            claimed: HashSet::new(),
        }
    }

    /// Note one listing: the new `windows` on the workspace, and the window
    /// [`match_apps`] gave each command.
    pub fn note(&mut self, windows: impl Iterator<Item = Id>, slots: &[Option<Id>]) {
        self.seen.extend(windows);
        for (i, id) in slots.iter().enumerate() {
            if let Some(id) = id {
                self.opened.insert(i);
                self.claimed.insert(id.clone());
            }
        }
    }

    /// The programs of `commands` that never had a window and are `missing`.
    ///
    /// None once a window appeared that matches no command: it may belong to
    /// any of them.
    pub fn missing(&self, commands: &[Vec<String>], missing: impl Fn(&str) -> bool) -> Vec<String> {
        if !self.seen.is_subset(&self.claimed) {
            return Vec::new();
        }
        let unopened = commands
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.opened.contains(i))
            .filter_map(|(_, command)| command.first());
        unopened
            .filter(|program| missing(program))
            .cloned()
            .collect()
    }
}

/// Runs its arguments in order, each in its own `sh -c`, so a hook that
/// exits or fails to parse cannot stop the ones after it. Redirects because
/// Umbriel hands what it launches its own output.
const HOOK_RUNNER: &str =
    r#"exec </dev/null >/dev/null 2>&1; for hook in "$@"; do sh -c "$hook"; done"#;

/// The argument vector that runs `commands` through [`HOOK_RUNNER`] with
/// `env` set, or `None` when there are no commands.
///
/// niri's `Spawn` takes no environment, so `env` sets it. Every name in
/// `env` must be a valid variable name, so that `env` never reads an entry
/// as an option.
fn hook_spawn_command(commands: &[String], env: &[(String, String)]) -> Option<Vec<String>> {
    if commands.is_empty() {
        return None;
    }
    let mut argv = vec!["env".to_string()];
    argv.extend(env.iter().map(|(name, value)| format!("{name}={value}")));
    argv.extend(["sh", "-c", HOOK_RUNNER, "niri-dynamic-workspaces"].map(String::from));
    argv.extend(commands.iter().cloned());
    Some(argv)
}

/// Run hook `commands` in the background through `spawn`, one after another,
/// each through `sh -c` with `env` set. No-op without commands.
///
/// Like a template's programs, hooks run in the compositor's environment and
/// outlive this process; their output is discarded.
pub fn run_hooks(
    commands: &[String],
    env: &[(String, String)],
    spawn: impl FnOnce(&[String]) -> anyhow::Result<()>,
) {
    let Some(command) = hook_spawn_command(commands, env) else {
        return;
    };
    // The workspace action already happened; a hook launch failure must not fail it.
    if let Err(e) = spawn(&command) {
        eprintln!("warning: failed to launch hooks: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    fn env_pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn basename_strips_leading_path() {
        assert_eq!(basename("firefox"), "firefox");
        assert_eq!(basename("/usr/bin/firefox"), "firefox");
        assert_eq!(basename("/opt/my apps/firefox"), "firefox");
    }

    #[test]
    fn app_id_matches_variants() {
        assert!(app_id_matches("org.mozilla.firefox", "firefox"));
        assert!(app_id_matches("org.mozilla.Firefox", "firefox")); // case insensitive
        assert!(app_id_matches("firefox", "firefox")); // no dots
        assert!(!app_id_matches("org.mozilla.firefox", "chrome"));
        assert!(!app_id_matches("org.mozilla.firefox", "fire")); // partial segment
    }

    #[test]
    fn word_matches_segments_and_whole_ids() {
        assert!(word_matches("org.mozilla.firefox", "/usr/bin/firefox"));
        assert!(word_matches("com.slack.Slack", "com.slack.slack"));
        // A flatpak's exported launcher.
        assert!(word_matches(
            "com.slack.Slack",
            "/var/lib/flatpak/exports/bin/com.slack.Slack"
        ));
        assert!(!word_matches("", "/home/me/dev/"));
        assert!(!word_matches("org.mozilla.firefox", "--"));
    }

    #[test]
    fn only_a_program_that_is_no_executable_is_missing() {
        let dir = std::env::temp_dir().join(format!("ndw-is-missing-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        for (name, mode) in [("tool", 0o755), ("notes", 0o644)] {
            let file = dir.join(name);
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([Path::new("/nonexistent"), &dir]).unwrap();
        let missing = |program: &str| is_missing_from(program, Some(&path));
        let in_dir = |name: &str| format!("{}/{name}", dir.display());

        assert!(!missing("tool"));
        assert!(!missing(&in_dir("tool")));
        for program in ["tol", "notes", "subdir"] {
            assert!(missing(program), "{program}");
            assert!(missing(&in_dir(program)), "{program}");
        }
        // Where these lead is not known here.
        assert!(!missing("./tol"));
        assert!(!is_missing_from("tol", None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_program_is_named_unless_a_window_may_be_its_own() {
        let commands = [
            strings(&["foot"]),
            strings(&["typo", "-x"]),
            strings(&["tray"]),
        ];
        let missing = |openings: &Openings<u64>| openings.missing(&commands, |p| p == "typo");

        let mut openings = Openings::new();
        assert_eq!(missing(&openings), ["typo"]);
        openings.note([1].into_iter(), &[Some(1), None, None]);
        assert_eq!(missing(&openings), ["typo"]);
        // Closed again, and a window no command claims.
        openings.note([2].into_iter(), &[None, None, None]);
        assert!(missing(&openings).is_empty());

        // It was found after all, on another PATH.
        let mut openings = Openings::new();
        openings.note([1].into_iter(), &[None, Some(1), None]);
        openings.note([].into_iter(), &[None, None, None]);
        assert!(missing(&openings).is_empty());
    }

    #[test]
    fn hook_spawn_command_is_none_without_hooks() {
        assert_eq!(
            hook_spawn_command(&[], &env_pairs(&[("NDW_WORKSPACE_KEY", "a")])),
            None
        );
    }

    #[test]
    fn hook_spawn_command_sets_env_then_runs_hooks_in_order() {
        let env = env_pairs(&[
            ("NDW_WORKSPACE_NAME", "dyn-a My Project"),
            ("NDW_WORKSPACE_KEY", "a"),
        ]);

        let command = hook_spawn_command(&strings(&["h1", "h2"]), &env).unwrap();

        assert_eq!(
            command,
            strings(&[
                "env",
                "NDW_WORKSPACE_NAME=dyn-a My Project",
                "NDW_WORKSPACE_KEY=a",
                "sh",
                "-c",
                HOOK_RUNNER,
                "niri-dynamic-workspaces",
                "h1",
                "h2",
            ])
        );
    }

    #[test]
    fn hook_runner_isolates_failing_hooks() {
        let out = std::env::temp_dir().join(format!("ndw-hook-runner-{}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let env = env_pairs(&[("NDW_WORKSPACE_KEY", "a"), ("OUT", out.to_str().unwrap())]);
        let hooks = strings(&[
            r#"echo one >>"$OUT""#,
            "exit 3",
            "echo 'unterminated",
            r#"echo "$NDW_WORKSPACE_KEY" >>"$OUT""#,
        ]);
        let argv = hook_spawn_command(&hooks, &env).unwrap();

        std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();

        let written = std::fs::read_to_string(&out);
        let _ = std::fs::remove_file(&out);
        assert_eq!(written.unwrap(), "one\na\n");
    }

    #[test]
    fn run_hooks_spawns_once_and_only_with_hooks() {
        let mut spawned = Vec::new();
        let env = env_pairs(&[("NDW_WORKSPACE_KEY", "a")]);
        for hooks in [&["h1", "h2"][..], &[]] {
            run_hooks(&strings(hooks), &env, |command| {
                spawned.push(command.to_vec());
                // Not the caller's problem: it only warns.
                anyhow::bail!("no such compositor")
            });
        }
        assert_eq!(
            spawned,
            [hook_spawn_command(&strings(&["h1", "h2"]), &env).unwrap()]
        );
    }
}
