//! Programs and hooks, as every compositor launches them: which window
//! belongs to which program, and the command that runs the hooks.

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
