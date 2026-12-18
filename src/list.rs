//! The `list` command: the workspaces that have a key, for scripts.
use serde::Serialize;

use crate::backend::{self, Backend};
use crate::config::{self, ResolvedConfig};

/// One workspace in `list --json`. README documents the fields: more may be
/// added, but none changed or removed.
#[derive(Debug, PartialEq, Serialize)]
struct Entry {
    key: char,
    /// The compositor's name for it, title included.
    name: String,
    /// The name its card shows.
    title: Option<String>,
    output: Option<String>,
    focused: bool,
    /// The visible workspace of its output.
    active: bool,
    urgent: bool,
    windows: usize,
    cwd: Option<String>,
}

/// The live dynamic workspaces and the existing pinned ones, in keyboard
/// order, as one line each or as a JSON array.
pub fn render(
    backend: &dyn Backend,
    config: &ResolvedConfig,
    json: bool,
) -> anyhow::Result<String> {
    let mut entries = entries(
        &backend.list_workspaces()?,
        &backend.list_windows()?,
        config,
        |a, b| backend.same_workspace_name(a, b),
    );
    for entry in &mut entries {
        if !config.static_workspaces.contains_key(&entry.key) {
            entry.cwd = backend
                .recorded_cwd(&config.workspace_prefix, entry.key, &entry.name)?
                .map(|cwd| cwd.to_string_lossy().into_owned());
        }
    }
    if json {
        return Ok(serde_json::to_string_pretty(&entries)? + "\n");
    }
    Ok(entries.iter().map(line).collect())
}

/// `cwd` is left unset: reading it takes the backend.
fn entries(
    workspaces: &[backend::Workspace],
    windows: &[backend::Window],
    config: &ResolvedConfig,
    same_name: impl Fn(&str, &str) -> bool,
) -> Vec<Entry> {
    // A key acts on what it is mapped to, which hides a dynamic workspace there.
    let is_mapped =
        |ch| config.static_workspaces.contains_key(&ch) || config.scratchpads.contains_key(&ch);
    let dynamic = workspaces.iter().filter_map(|ws| {
        let (ch, title) =
            config::parse_dynamic_name(ws.name.as_deref()?, &config.workspace_prefix)?;
        (!is_mapped(ch)).then_some((ch, title, ws))
    });
    let pinned = config.static_workspaces.iter().filter_map(|(&ch, target)| {
        let ws = workspaces
            .iter()
            .find(|ws| ws.name.as_deref().is_some_and(|n| same_name(n, target)))?;
        Some((ch, None, ws))
    });

    let mut entries: Vec<Entry> = dynamic
        .chain(pinned)
        .map(|(key, title, ws)| {
            let held = || windows.iter().filter(|w| w.workspace_id == Some(ws.id));
            Entry {
                key,
                name: ws.name.clone().unwrap_or_default(),
                title: config.live_name(key, title),
                output: ws.output.clone(),
                focused: ws.is_focused,
                active: ws.is_active,
                urgent: ws.is_urgent || held().any(|w| w.is_urgent),
                windows: held().count(),
                cwd: None,
            }
        })
        .collect();
    let keys = || config.layout.rows.iter().copied().flatten();
    entries.sort_by_key(|entry| keys().position(|&ch| ch == entry.key));
    entries
}

/// Key and display name, tab-separated. A control character in a title would
/// break the format, so it becomes a space.
fn line(entry: &Entry) -> String {
    let name = entry.title.as_ref().unwrap_or(&entry.name);
    format!(
        "{}\t{}\n",
        entry.key,
        name.replace(|c: char| c.is_control(), " ")
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::backend::test_helpers::{test_window, test_workspace};

    fn config(toml: &str) -> ResolvedConfig {
        let config = config::parse_config(toml, Path::new("config.toml"));
        assert!(config.diagnostics.is_empty(), "{:?}", config.diagnostics);
        config
    }

    fn list(
        workspaces: &[backend::Workspace],
        windows: &[backend::Window],
        config: &ResolvedConfig,
    ) -> Vec<Entry> {
        entries(workspaces, windows, config, str::eq_ignore_ascii_case)
    }

    #[test]
    fn lists_keyed_workspaces_in_keyboard_order() {
        let workspaces = [
            test_workspace(1, Some("dyn-a My Project"), true),
            test_workspace(2, Some("dyn-q"), false),
            test_workspace(3, Some("dyn-1"), false),
            test_workspace(4, Some("Mail"), false),
            test_workspace(5, Some("unmapped"), false),
            test_workspace(6, None, false),
            test_workspace(7, Some("dyn-x Hidden"), false),
            test_workspace(8, Some("dyn-t Hidden"), false),
        ];
        let config = config(
            "[workspace.x]\nstatic = \"mail\"\n\
             [workspace.p]\nstatic = \"missing\"\n\
             [workspace.t]\nscratchpad = \"pad\"\n\
             [workspace.b]\nname = \"Not created\"\n",
        );
        let lines: String = list(&workspaces, &[], &config).iter().map(line).collect();
        assert_eq!(lines, "1\tdyn-1\nq\tdyn-q\na\tMy Project\nx\tMail\n");
    }

    #[test]
    fn order_follows_the_layout() {
        let workspaces = ["dyn-q", "dyn-a"].map(|name| test_workspace(1, Some(name), false));
        let keys = |layout: &str| -> String {
            let config = config(&format!("[general]\nlayout = \"{layout}\"\n"));
            let entries = list(&workspaces, &[], &config);
            entries.iter().map(|entry| entry.key).collect()
        };
        assert_eq!(keys("qwerty"), "qa");
        assert_eq!(keys("azerty"), "aq");
    }

    #[test]
    fn title_is_the_name_on_the_card() {
        let workspaces = [
            test_workspace(1, Some("dyn-a Title"), false),
            test_workspace(2, Some("dyn-s"), false),
            test_workspace(3, Some("01"), false),
        ];
        let config = config(
            "[workspace.a]\nname = \"Named\"\n[workspace.d]\nstatic = \"01\"\nname = \"Main\"\n",
        );
        let titles: Vec<_> = list(&workspaces, &[], &config)
            .into_iter()
            .map(|entry| (entry.name, entry.title))
            .collect();
        let expected = [
            ("dyn-a Title", Some("Named")),
            ("dyn-s", None),
            ("01", Some("Main")),
        ];
        assert_eq!(
            titles,
            expected.map(|(name, title)| (name.to_owned(), title.map(str::to_owned)))
        );
    }

    #[test]
    fn urgency_and_count_come_from_the_windows() {
        let workspaces = [
            test_workspace(1, Some("dyn-a"), true),
            test_workspace(2, Some("dyn-s"), false),
        ];
        let mut urgent = test_window(2, 2, "slack");
        urgent.is_urgent = true;
        let windows = [test_window(1, 2, "kitty"), urgent];
        let entries = list(&workspaces, &windows, &config(""));
        assert!(entries[0].focused && !entries[0].urgent && entries[0].windows == 0);
        assert!(!entries[1].focused && entries[1].urgent && entries[1].windows == 2);
    }

    #[test]
    fn json_has_every_documented_field() {
        let entries = list(&[test_workspace(1, Some("dyn-a"), true)], &[], &config(""));
        assert_eq!(
            serde_json::to_value(&entries).unwrap(),
            serde_json::json!([{
                "key": "a",
                "name": "dyn-a",
                "title": null,
                "output": "DP-1",
                "focused": true,
                "active": false,
                "urgent": false,
                "windows": 0,
                "cwd": null,
            }])
        );
    }

    #[test]
    fn line_keeps_to_one_line_and_two_columns() {
        let workspaces = [test_workspace(1, Some("dyn-a one\ttwo\nthree"), false)];
        assert_eq!(
            line(&list(&workspaces, &[], &config(""))[0]),
            "a\tone two three\n"
        );
    }
}
