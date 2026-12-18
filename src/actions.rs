//! Workspace action choreography shared by the CLI and the overlay UI:
//! compositor call → on-create/on-delete hooks. A backend's leftover work and
//! delete completion run in the background while the application is held.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Context as _;
use gtk4::gio;
use gtk4::prelude::*;

use crate::backend::{self, Background, Create};
use crate::config::{self, ResolvedConfig, Select, Template, VariableType};
use crate::notify;

/// Template context passed to on-create hooks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookInfo {
    pub template_name: Option<String>,
    pub variables: HashMap<String, String>,
}

/// How to create a workspace.
#[derive(Debug, Default)]
pub struct CreateRequest {
    /// Full name, title included.
    pub ws_name: String,
    /// Command strings; `{{name}}` placeholders are filled from `hook_info`.
    pub programs: Vec<String>,
    pub hook_info: HookInfo,
    /// The local working directory its processes start in, already resolved
    /// with the template's variable values.
    pub cwd: Option<String>,
}

impl CreateRequest {
    /// The workspace for `ch` from `template` and a value for each of its
    /// variables, or without a template from the key's programs.
    ///
    /// `title` replaces the template's title, and a blank one leaves the
    /// workspace untitled.
    pub fn from_template(
        config: &ResolvedConfig,
        ch: char,
        template: Option<&Template>,
        values: HashMap<String, String>,
        title: Option<&str>,
    ) -> Self {
        let title = match (title, template) {
            (Some(title), _) => Some(title.trim().to_string()),
            (None, Some(t)) => {
                config::resolve_workspace_title(t.title.as_deref(), &t.variables, &values)
            }
            (None, None) => None,
        };
        let programs = template.map_or_else(|| config.programs_for(ch), |t| &t.programs);
        Self {
            ws_name: config::workspace_name_with_title(
                &config.workspace_prefix,
                ch,
                title.as_deref(),
            ),
            programs: programs.to_vec(),
            cwd: config::resolve_cwd(template.and_then(|t| t.cwd.as_deref()), &values),
            hook_info: HookInfo {
                template_name: template.map(|t| t.name.clone()),
                variables: values,
            },
        }
    }
}

/// Resolve how the CLI creates the workspace for `ch`: from `template`, or
/// else the key's own template, filled with `vars` (`NAME`, `VALUE` pairs,
/// the last one winning); without either, from the key's programs.
///
/// `title` is that of [`CreateRequest::from_template`].
///
/// # Errors
/// When `template` does not exist, when `vars` are given without a
/// template, name a variable the template lacks, or miss one it declares.
pub fn resolve_create_request(
    config: &ResolvedConfig,
    ch: char,
    template: Option<&str>,
    vars: &[(String, String)],
    title: Option<&str>,
) -> anyhow::Result<CreateRequest> {
    let (template, values) = resolve_template(config, ch, template, vars)?;
    if let Some(template) = template {
        let missing = missing_variables(template, &values);
        anyhow::ensure!(
            missing.is_empty(),
            "template '{}' needs --var for: {} (or --ask for a form)",
            template.name,
            missing.join(", ")
        );
    }
    Ok(CreateRequest::from_template(
        config, ch, template, values, title,
    ))
}

/// What has to be asked before a workspace can be created.
#[derive(Debug)]
pub enum Question {
    /// Which template to use, if any.
    Template,
    /// The variables of `template`, of which some are `given`.
    Variables {
        template: Template,
        given: HashMap<String, String>,
    },
}

/// What `switch KEY --ask` asks, as the overlay does for the same key; `None`
/// when [`resolve_create_request`] has all it needs.
///
/// # Errors
/// As [`resolve_create_request`], except that variables may be missing.
pub fn open_question(
    config: &ResolvedConfig,
    ch: char,
    template: Option<&str>,
    vars: &[(String, String)],
) -> anyhow::Result<Option<Question>> {
    let (template, given) = resolve_template(config, ch, template, vars)?;
    Ok(match template {
        Some(t) if !missing_variables(t, &given).is_empty() => Some(Question::Variables {
            template: t.clone(),
            given,
        }),
        None if config.should_show_templates(ch) => Some(Question::Template),
        _ => None,
    })
}

/// The template the CLI creates the workspace for `ch` from, if any, and the
/// values `vars` gives its variables.
fn resolve_template<'a>(
    config: &'a ResolvedConfig,
    ch: char,
    template: Option<&str>,
    vars: &[(String, String)],
) -> anyhow::Result<(Option<&'a Template>, HashMap<String, String>)> {
    let template = match template {
        Some(name) => Some(find_template(config, name)?),
        None => config.template_for(ch),
    };
    let mut values = HashMap::new();
    let Some(template) = template else {
        anyhow::ensure!(vars.is_empty(), "--var needs a template");
        return Ok((None, values));
    };
    for (var, value) in vars {
        let Some(declared) = template.variables.iter().find(|v| v.name == *var) else {
            let declared: Vec<&str> = template.variables.iter().map(|v| v.name.as_str()).collect();
            anyhow::bail!(
                "template '{}' has no variable '{var}' (it has: {})",
                template.name,
                if declared.is_empty() {
                    "none".to_string()
                } else {
                    declared.join(", ")
                }
            );
        };
        let value = match declared.var_type {
            VariableType::Select(Select::Dirs { .. }) => config::expand_tilde(value),
            _ => value.clone(),
        };
        values.insert(var.clone(), value);
    }
    Ok((Some(template), values))
}

/// The variables of `template` without a value, in declaration order.
fn missing_variables<'a>(template: &'a Template, values: &HashMap<String, String>) -> Vec<&'a str> {
    let names = template.variables.iter().map(|v| v.name.as_str());
    names.filter(|name| !values.contains_key(*name)).collect()
}

/// The template named `name`; the error lists the configured ones.
fn find_template<'a>(config: &'a ResolvedConfig, name: &str) -> anyhow::Result<&'a Template> {
    if let Some(template) = config.templates.iter().find(|t| t.name == name) {
        return Ok(template);
    }
    let known: Vec<&str> = config.templates.iter().map(|t| t.name.as_str()).collect();
    if known.is_empty() {
        anyhow::bail!("unknown template '{name}': no templates are configured");
    }
    anyhow::bail!("unknown template '{name}' (known: {})", known.join(", "))
}

/// Switch to the workspace for `ch`, creating it as `request` says if needed:
/// spawn its programs and run the on-create hooks. A malformed command fails
/// before anything is created.
///
/// Work the backend leaves over runs on a background thread; see
/// [`run_held`].
pub fn switch_workspace(
    app: &gtk4::Application,
    config: &ResolvedConfig,
    ch: char,
    request: &CreateRequest,
) -> anyhow::Result<()> {
    let commands = request
        .programs
        .iter()
        .map(|program| {
            config::build_argv(program, &request.hook_info.variables)
                .with_context(|| format!("failed to parse command '{program}'"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let switched = backend::current().switch_workspace(&Create {
        prefix: &config.workspace_prefix,
        ch,
        ws_name: &request.ws_name,
        commands: &commands,
        cwd: request.cwd.as_deref(),
    })?;
    if let Some(job) = switched.background {
        run_held(app, job, request.ws_name.clone());
    }
    if switched.created {
        run_create_hooks(config, ch, request);
    }
    Ok(())
}

/// Run the global on-create hooks, then those of `request`'s template.
fn run_create_hooks(config: &ResolvedConfig, ch: char, request: &CreateRequest) {
    let hook_info = &request.hook_info;
    let hooks = config::collect_create_hooks(config, hook_info.template_name.as_deref());
    let env = config::build_hook_env(
        &request.ws_name,
        ch,
        request.cwd.as_deref().map(Path::new),
        hook_info.template_name.as_deref(),
        &hook_info.variables,
    );
    backend::current().run_hooks(&hooks, &env);
}

/// Delete the workspace for `ch`: ask its windows to close, then, on a
/// background thread once they have, unset its name and run the on-delete
/// hooks with that name and the directory recorded for it.
///
/// Errors from finding the workspace or asking its windows to close are
/// returned directly. `on_done` gets the background outcome on the main
/// thread, while the application is still held: a window still open after
/// a few seconds fails it, and the workspace keeps its name without running
/// hooks.
pub fn delete_workspace(
    app: &gtk4::Application,
    config: &ResolvedConfig,
    ch: char,
    on_done: impl FnOnce(anyhow::Result<()>) + 'static,
) -> anyhow::Result<()> {
    let backend = backend::current();
    let prefix = config.workspace_prefix.clone();
    let pending = backend.begin_delete(&prefix, ch)?;
    let on_delete = config.hooks.on_delete.clone();
    let finish = move || {
        if backend.finish_delete(&prefix, ch, &pending)? {
            let env = config::build_hook_env(
                &pending.name,
                ch,
                pending.cwd.as_deref(),
                None,
                &HashMap::new(),
            );
            backend.run_hooks(&on_delete, &env);
        }
        Ok(())
    };
    // Held like run_held: a CLI caller waits for the outcome.
    let guard = app.hold();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(finish)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("workspace delete panicked")));
        on_done(result);
        drop(guard);
    });
    Ok(())
}

/// Move a window (`None`: the focused one) to a workspace, creating it if
/// needed, and run the global on-create hooks when it was created. With
/// `follow`, focus goes along with a focused window.
///
/// No programs are spawned: the moved window is the workspace's content.
/// Errors, creating nothing, when `window_id` is `None` and no window is focused.
pub fn move_window(
    config: &ResolvedConfig,
    ch: char,
    ws_name: &str,
    window_id: Option<u64>,
    follow: bool,
) -> anyhow::Result<()> {
    let created =
        backend::current().move_window(&config.workspace_prefix, ch, ws_name, window_id, follow)?;
    if created {
        let request = CreateRequest {
            ws_name: ws_name.to_string(),
            ..Default::default()
        };
        run_create_hooks(config, ch, &request);
    }
    Ok(())
}

/// Run `job` on a blocking thread, holding the application alive until it
/// returns, and report the programs it found missing on `ws_name`.
///
/// The hold guard prevents two failure modes: without it, a non-daemon
/// process exits when the overlay closes (killing the job mid-poll), and
/// running it inline would block the daemon's main loop for as long as it
/// polls.
fn run_held(app: &gtk4::Application, job: Background, ws_name: String) {
    let guard = app.hold();
    glib::spawn_future_local(async move {
        let missing = gio::spawn_blocking(job).await.unwrap_or_default();
        if !missing.is_empty() {
            let message = missing_programs(&missing, &ws_name);
            eprintln!("warning: {message}");
            notify::send("Program not found", &message).await;
        }
        drop(guard);
    });
}

fn missing_programs(missing: &[String], ws_name: &str) -> String {
    let names: Vec<String> = missing.iter().map(|name| format!("'{name}'")).collect();
    format!(
        "{} opened no window on '{ws_name}' and {} not found",
        names.join(", "),
        if missing.len() == 1 { "was" } else { "were" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Templates for [`resolve_create_request`]: `dev` with a dir variable and
    /// a title, `note` with one text variable, `beta` with none, and `place`
    /// with a `cwd`. Key x is bound to beta and y to note.
    const TEMPLATES: &str = r#"
[workspace.a]
programs = ["firefox"]

[workspace.x]
template = "beta"

[workspace.y]
template = "note"

[template.dev]
programs = ["code {{project}}", "kitty {{branch}}"]
title = "dev: {{project|basename}}"

[template.dev.variables.project]
name = "Project"
type = "dir"
dirs = ["~/dev"]

[template.dev.variables.branch]
name = "Branch"

[template.note]
programs = ["gnome-text-editor {{topic}}"]

[template.note.variables.topic]
name = "Topic"

[template.beta]
programs = ["true"]
title = "BETA"

[template.place]
programs = ["true"]
cwd = "{{project}}"

[template.place.variables.project]
name = "Project"
type = "text"
"#;

    fn request(
        ch: char,
        template: Option<&str>,
        vars: &[(&str, &str)],
        title: Option<&str>,
    ) -> anyhow::Result<CreateRequest> {
        let (config, warnings) = config::resolve_toml(TEMPLATES);
        assert!(warnings.is_empty(), "{warnings:?}");
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        resolve_create_request(&config, ch, template, &vars, title)
    }

    #[test]
    fn create_request_carries_the_template_cwd() {
        let req = request('p', Some("place"), &[("project", "/home/u/my proj")], None).unwrap();
        assert_eq!(req.cwd.as_deref(), Some("/home/u/my proj"));
        let (config, _) = config::resolve_toml(
            r#"
[template.dev]
programs = ["true"]
cwd = "{{project}}/sub"

[template.dev.variables.project]
name = "Project"
type = "text"
"#,
        );
        let values = [("project".to_string(), "/home/u/app".to_string())];
        let req = resolve_create_request(&config, 'p', Some("dev"), &values, None).unwrap();
        assert_eq!(req.cwd.as_deref(), Some("/home/u/app/sub"));
    }

    #[test]
    fn create_request_without_template_has_no_cwd() {
        assert_eq!(request('a', None, &[], None).unwrap().cwd, None);
        assert_eq!(request('b', Some("beta"), &[], None).unwrap().cwd, None);
        // An empty or relative value records nothing.
        assert_eq!(
            request('p', Some("place"), &[("project", " ")], None)
                .unwrap()
                .cwd,
            None
        );
        assert_eq!(
            request('p', Some("place"), &[("project", "rel")], None)
                .unwrap()
                .cwd,
            None
        );
    }

    #[test]
    fn create_request_from_the_empty_option_takes_the_default_programs() {
        let (config, _) = config::resolve_toml("[general]\ndefault_programs = [\"kitty\"]");
        let req = CreateRequest::from_template(&config, 'a', None, HashMap::new(), None);
        assert_eq!(req.ws_name, "dyn-a");
        assert_eq!(req.programs, ["kitty"]);
        assert_eq!(req.hook_info, HookInfo::default());
        assert_eq!(req.cwd, None);
    }

    fn error(result: anyhow::Result<CreateRequest>) -> String {
        result.unwrap_err().to_string()
    }

    #[test]
    fn create_request_plain_key_uses_key_programs_and_title() {
        let req = request('a', None, &[], None).unwrap();
        assert_eq!(req.ws_name, "dyn-a");
        assert_eq!(req.programs, ["firefox"]);
        assert_eq!(req.hook_info, HookInfo::default());

        let req = request('a', None, &[], Some(" Notes ")).unwrap();
        assert_eq!(req.ws_name, "dyn-a Notes");
        assert!(request('b', None, &[], None).unwrap().programs.is_empty());
    }

    #[test]
    fn create_request_template_resolves_title_programs_and_hook_info() {
        let req = request(
            'p',
            Some("dev"),
            &[
                ("project", "/home/u/old"),
                ("branch", "main"),
                ("project", "/home/u/proj"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(req.ws_name, "dyn-p dev: proj");
        // Placeholders are filled in by switch_workspace.
        assert_eq!(req.programs, ["code {{project}}", "kitty {{branch}}"]);
        assert_eq!(req.hook_info.template_name.as_deref(), Some("dev"));
        assert_eq!(
            req.hook_info.variables,
            HashMap::from([
                ("project".to_string(), "/home/u/proj".to_string()),
                ("branch".to_string(), "main".to_string()),
            ])
        );
    }

    #[test]
    fn create_request_auto_title_from_first_variable() {
        let req = request('n', Some("note"), &[("topic", "groceries")], None).unwrap();
        assert_eq!(req.ws_name, "dyn-n groceries");
    }

    #[test]
    fn create_request_title_override_wins_and_empty_clears() {
        let vars = [("topic", "groceries")];
        let req = request('n', Some("note"), &vars, Some("Shopping")).unwrap();
        assert_eq!(req.ws_name, "dyn-n Shopping");
        let req = request('n', Some("note"), &vars, Some(" ")).unwrap();
        assert_eq!(req.ws_name, "dyn-n");
    }

    #[test]
    fn create_request_template_without_variables_uses_raw_title() {
        let req = request('b', Some("beta"), &[], None).unwrap();
        assert_eq!(req.ws_name, "dyn-b BETA");
        assert_eq!(req.programs, ["true"]);
        assert!(req.hook_info.variables.is_empty());
    }

    #[test]
    fn create_request_unknown_template_lists_known() {
        assert_eq!(
            error(request('a', Some("Dev"), &[], None)),
            "unknown template 'Dev' (known: dev, note, beta, place)"
        );
        let (config, _) = config::resolve_toml("");
        assert_eq!(
            error(resolve_create_request(&config, 'a', Some("dev"), &[], None)),
            "unknown template 'dev': no templates are configured"
        );
    }

    #[test]
    fn create_request_missing_variable_errors() {
        assert_eq!(
            error(request('p', Some("dev"), &[], None)),
            "template 'dev' needs --var for: project, branch (or --ask for a form)"
        );
        assert_eq!(
            error(request('p', Some("dev"), &[("branch", "main")], None)),
            "template 'dev' needs --var for: project (or --ask for a form)"
        );
    }

    #[test]
    fn create_request_undeclared_variable_errors() {
        assert_eq!(
            error(request('p', Some("note"), &[("project", "x")], None)),
            "template 'note' has no variable 'project' (it has: topic)"
        );
        assert_eq!(
            error(request('b', Some("beta"), &[("x", "y")], None)),
            "template 'beta' has no variable 'x' (it has: none)"
        );
    }

    #[test]
    fn create_request_var_without_template_errors() {
        assert_eq!(
            error(request('a', None, &[("topic", "x")], None)),
            "--var needs a template"
        );
    }

    #[test]
    fn create_request_uses_bound_template() {
        let req = request('x', None, &[], None).unwrap();
        assert_eq!(req.ws_name, "dyn-x BETA");
        assert_eq!(req.programs, ["true"]);
        assert_eq!(req.hook_info.template_name.as_deref(), Some("beta"));
    }

    #[test]
    fn create_request_explicit_template_beats_binding() {
        let req = request('x', Some("note"), &[("topic", "groceries")], None).unwrap();
        assert_eq!(req.ws_name, "dyn-x groceries");
        assert_eq!(req.hook_info.template_name.as_deref(), Some("note"));
    }

    #[test]
    fn create_request_bound_template_with_variables_needs_vars() {
        assert_eq!(
            error(request('y', None, &[], None)),
            "template 'note' needs --var for: topic (or --ask for a form)"
        );
    }

    #[test]
    fn create_request_bound_template_accepts_vars_without_flag() {
        let req = request('y', None, &[("topic", "groceries")], Some("Shop")).unwrap();
        assert_eq!(req.ws_name, "dyn-y Shop");
        assert_eq!(req.hook_info.variables["topic"], "groceries");
    }

    #[test]
    fn missing_programs_are_named() {
        let message = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
            missing_programs(&names, "dyn-w Notes")
        };
        assert_eq!(
            message(&["typo"]),
            "'typo' opened no window on 'dyn-w Notes' and was not found"
        );
        assert_eq!(
            message(&["a", "b"]),
            "'a', 'b' opened no window on 'dyn-w Notes' and were not found"
        );
    }

    fn question(
        config: &str,
        ch: char,
        template: Option<&str>,
        vars: &[(&str, &str)],
    ) -> anyhow::Result<Option<Question>> {
        let (config, _) = config::resolve_toml(config);
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        open_question(&config, ch, template, &vars)
    }

    #[test]
    fn ask_for_the_missing_variables_of_the_template() {
        // The key's own template, then the named one, which wins.
        for (ch, template, name) in [('y', None, "note"), ('y', Some("place"), "place")] {
            let Some(Question::Variables { template, given }) =
                question(TEMPLATES, ch, template, &[]).unwrap()
            else {
                panic!("{name} has a variable to ask for");
            };
            assert_eq!(template.name, name);
            assert!(given.is_empty());
        }

        let vars = [("project", "~/dev/app")];
        let Some(Question::Variables { given, .. }) =
            question(TEMPLATES, 'p', Some("dev"), &vars).unwrap()
        else {
            panic!("branch is missing");
        };
        assert_eq!(
            given,
            HashMap::from([("project".to_string(), config::expand_tilde("~/dev/app"))])
        );
    }

    #[test]
    fn ask_nothing_when_everything_is_given() {
        let asked = |ch, template, vars: &[_]| question(TEMPLATES, ch, template, vars).unwrap();
        assert!(asked('y', None, &[("topic", "")]).is_none());
        assert!(asked('x', None, &[]).is_none(), "no variables");
        // Like the overlay, a key with its own programs skips the picker.
        assert!(asked('a', None, &[]).is_none());
        assert!(asked('p', None, &[]).is_some());
    }

    #[test]
    fn ask_for_a_template_only_when_there_is_one_to_pick() {
        let asked = question(TEMPLATES, 'p', None, &[]).unwrap();
        assert!(matches!(asked, Some(Question::Template)));
        assert!(question("", 'p', None, &[]).unwrap().is_none());
        let bound = "[template.t]\nprograms = ['true']\n[workspace.x]\ntemplate = 't'";
        assert!(question(bound, 'p', None, &[]).unwrap().is_none());
    }

    #[test]
    fn ask_still_refuses_what_no_form_can_fix() {
        let error = |template, vars: &[_]| {
            let asked = question(TEMPLATES, 'p', template, vars);
            asked.unwrap_err().to_string()
        };
        assert!(error(Some("nope"), &[]).starts_with("unknown template 'nope'"));
        assert!(error(Some("note"), &[("x", "")]).contains("has no variable 'x'"));
        assert_eq!(error(None, &[("x", "")]), "--var needs a template");
    }

    #[test]
    fn create_request_dir_value_expands_tilde() {
        let req = request(
            'p',
            Some("dev"),
            &[("project", "~/dev/app"), ("branch", "~/x")],
            None,
        )
        .unwrap();
        let vars = &req.hook_info.variables;
        assert_eq!(vars["project"], config::expand_tilde("~/dev/app"));
        // Only dir variables name paths.
        assert_eq!(vars["branch"], "~/x");
    }
}
