use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use glib::Propagation;
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, GestureClick, Label, Orientation, PolicyType, ScrolledWindow};

use crate::actions::CreateRequest;
use crate::config::{ResolvedConfig, Template};

use super::keys;
use super::metrics::{apply_scaled_css, KeyboardMetrics};
use super::variables::show_variable_input;
use super::{
    append_problems, attach_close_on_backdrop_click, build_hint_footer, create_error_revealer,
    display_key_char, format_workspace_display, leave_subview, matches_close_keybind,
    new_key_controller, remove_app_controllers, scroll_to_child, switch_and_close,
    wrap_in_backdrop, wrap_index, ActionContext, Opener,
};

/// An option in the template picker: a template, or `None` for the built-in "Empty".
struct TemplateOption(Option<Template>);

impl TemplateOption {
    fn key(&self) -> Option<char> {
        match &self.0 {
            Some(template) => template.key,
            // Reserved during config resolution.
            None => Some('1'),
        }
    }

    fn name(&self) -> &str {
        self.0.as_ref().map_or("Empty", |t| &t.name)
    }

    fn programs<'a>(&'a self, config: &'a ResolvedConfig) -> &'a [String] {
        self.0
            .as_ref()
            .map_or(&config.default_programs, |t| &t.programs)
    }
}

fn build_template_options(config: &ResolvedConfig) -> Vec<TemplateOption> {
    std::iter::once(None)
        .chain(config.picker_templates().cloned().map(Some))
        .map(TemplateOption)
        .collect()
}

fn build_template_option_widget(
    opt: &TemplateOption,
    config: &ResolvedConfig,
    is_selected: bool,
    metrics: &KeyboardMetrics,
) -> GtkBox {
    let mut classes = vec!["template-option"];
    if is_selected {
        classes.push("selected");
    }

    let row = GtkBox::builder()
        .orientation(Orientation::Horizontal)
        .spacing(metrics.key_gap)
        .css_classes(classes)
        .build();

    // Key badge — styled like a small keyboard key
    let key_text = opt.key().map_or_else(String::new, display_key_char);
    let key_badge = Label::builder()
        .label(&key_text)
        .css_classes(["template-key"])
        .build();
    row.append(&key_badge);

    // Text column: name on top, programs below
    let text_box = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(0)
        .halign(Align::Start)
        .hexpand(true)
        .build();

    let name_label = Label::builder()
        .label(opt.name())
        .css_classes(["template-name"])
        .halign(Align::Start)
        .build();
    text_box.append(&name_label);

    let programs = opt.programs(config);
    if !programs.is_empty() {
        let programs_text = programs.join(", ");
        let programs_label = Label::builder()
            .label(&programs_text)
            .css_classes(["template-programs"])
            .halign(Align::Start)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .max_width_chars(40)
            .build();
        text_box.append(&programs_label);
    }

    row.append(&text_box);
    row
}

fn update_selection(option_widgets: &[GtkBox], selected: usize) {
    for (i, w) in option_widgets.iter().enumerate() {
        if i == selected {
            w.add_css_class("selected");
        } else {
            w.remove_css_class("selected");
        }
    }
}

/// Create the workspace for `ch` from `template` (`None`: the "Empty" option),
/// asking for its variables first if it has any.
pub(super) fn create_from_template(
    template: Option<&Template>,
    ch: char,
    ctx: &ActionContext,
    opener: Opener,
) {
    if let Some(template) = template.filter(|t| !t.variables.is_empty()) {
        show_variable_input(template, &HashMap::new(), ch, ctx, opener);
        return;
    }
    let request = CreateRequest::from_template(
        &ctx.session.config,
        ch,
        template,
        HashMap::new(),
        ctx.session.title.as_deref(),
    );
    switch_and_close(ch, &request, ctx);
}

pub(super) fn show_template_picker(ch: char, ctx: &ActionContext) {
    let window = &ctx.window;
    ctx.session.in_subview.set(true);
    remove_app_controllers(window);

    let config = &ctx.session.config;
    let metrics = ctx.session.metrics.get();
    // The overlay may have moved monitors since the grid applied its sizes.
    apply_scaled_css(&metrics.scaled_css_variables());

    let container = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(0)
        .css_classes(["content", "template-picker"])
        .halign(Align::Center)
        .valign(Align::Center)
        .build();

    // Title
    let title = Label::builder()
        .label(format!(
            "Create workspace {}",
            format_workspace_display(ch, config)
        ))
        .css_classes(["template-title"])
        .build();
    container.append(&title);

    // Error revealer
    let (error_label, error_revealer) = create_error_revealer();

    // Build template options
    let options = build_template_options(config);
    let option_count = options.len();

    // Build option widgets
    let list_box = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(metrics.key_gap / 2)
        .css_classes(["template-list"])
        .build();

    let selected_idx = Rc::new(Cell::new(0_usize));
    let option_widgets: Vec<GtkBox> = options
        .iter()
        .enumerate()
        .map(|(i, opt)| build_template_option_widget(opt, config, i == 0, &metrics))
        .collect();

    // Shared context for the template picker
    let picker_ctx = ActionContext {
        error_label,
        error_revealer: error_revealer.clone(),
        ..ctx.clone()
    };

    // Store options as Rc for sharing with handlers
    let options = Rc::new(options);
    let option_widgets_rc = Rc::new(option_widgets);

    for (i, widget) in option_widgets_rc.iter().enumerate() {
        list_box.append(widget);

        // Click handler
        let click_ctx = picker_ctx.clone();
        let click_options = options.clone();
        let click = GestureClick::new();
        click.connect_released(move |_, _, _, _| {
            create_from_template(click_options[i].0.as_ref(), ch, &click_ctx, Opener::Picker);
        });
        widget.add_controller(click);
    }

    // Wrap in scrolled window for many templates
    let scrolled = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .max_content_height(metrics.key_size * 5)
        .propagate_natural_height(true)
        .child(&list_box)
        .build();
    container.append(&scrolled);

    container.append(&error_revealer);

    container.append(&build_hint_footer(
        &metrics,
        &[
            "press key to select",
            "\u{2191}\u{2193} navigate",
            "Enter confirm",
            "Escape cancel",
        ],
    ));
    if ctx.session.asked {
        append_problems(&container, &ctx.session);
    }

    wrap_in_backdrop(window, &container);

    // Key handler
    attach_template_key_handler(
        &picker_ctx,
        &options,
        &option_widgets_rc,
        &scrolled,
        &selected_idx,
        option_count,
        ch,
    );
    attach_close_on_backdrop_click(window, &container);
}

fn attach_template_key_handler(
    ctx: &ActionContext,
    options: &Rc<Vec<TemplateOption>>,
    option_widgets: &Rc<Vec<GtkBox>>,
    scrolled: &ScrolledWindow,
    selected_idx: &Rc<Cell<usize>>,
    option_count: usize,
    ws_char: char,
) {
    let key_ctx = ctx.clone();
    let close_keybinds = ctx.session.config.close_keybinds.clone();
    let options = options.clone();
    let widgets = option_widgets.clone();
    let scrolled = scrolled.clone();
    let sel = selected_idx.clone();

    let key_controller = new_key_controller(&ctx.session);
    key_controller.connect_key_pressed(move |ctrl, key, keycode, _| {
        let Some(event) = keys::current_key_event(ctrl) else {
            return Propagation::Proceed;
        };
        // Close keybinds / Escape → go back to main view, if there was one
        if matches_close_keybind(&event, &close_keybinds) {
            key_ctx.session.held_key.hold(keycode);
            leave_subview(&key_ctx);
            return Propagation::Stop;
        }

        // Arrow Up/Down → navigate
        let is_up = key == gdk4::Key::Up || key == gdk4::Key::KP_Up;
        let is_down = key == gdk4::Key::Down || key == gdk4::Key::KP_Down;
        if is_up || is_down {
            let new_idx = wrap_index(sel.get(), option_count, is_down);
            sel.set(new_idx);
            update_selection(&widgets, new_idx);
            scroll_to_child(&scrolled, &widgets[new_idx]);
            return Propagation::Stop;
        }

        // Enter → confirm selected
        if key == gdk4::Key::Return || key == gdk4::Key::KP_Enter {
            key_ctx.session.held_key.hold(keycode);
            let idx = sel.get();
            create_from_template(options[idx].0.as_ref(), ws_char, &key_ctx, Opener::Picker);
            return Propagation::Stop;
        }

        // Shortcut keys — match template options
        if let Some((pressed, _)) = keys::workspace_key_press(&event).filter(|(_, m)| m.is_empty())
        {
            if let Some(opt) = options.iter().find(|o| o.key() == Some(pressed)) {
                key_ctx.session.held_key.hold(keycode);
                create_from_template(opt.0.as_ref(), ws_char, &key_ctx, Opener::Picker);
                return Propagation::Stop;
            }
        }

        Propagation::Proceed
    });
    ctx.window.add_controller(key_controller);
}

#[cfg(test)]
mod tests {
    use super::super::cards::tests::default_test_config;
    use super::*;

    #[test]
    fn build_template_options_empty_first_with_key_1() {
        use crate::config::Template;

        let mut config = default_test_config();
        config.default_programs = vec!["kitty".to_string()];
        config.templates = vec![
            Template {
                name: "dev".to_string(),
                programs: vec!["code".to_string()],
                key: Some('d'),
                variables: Vec::new(),
                on_create: Vec::new(),
                title: None,
                cwd: None,
            },
            Template {
                name: "browser".to_string(),
                programs: vec!["firefox".to_string()],
                key: Some('2'),
                variables: Vec::new(),
                on_create: Vec::new(),
                title: None,
                cwd: None,
            },
        ];

        let opts = build_template_options(&config);

        assert_eq!(opts.len(), 3);
        // First option is always "Empty" with key '1'
        assert_eq!(opts[0].name(), "Empty");
        assert_eq!(opts[0].key(), Some('1'));
        assert_eq!(opts[0].programs(&config), ["kitty"]);
        // Templates follow in config order
        assert_eq!(opts[1].name(), "dev");
        assert_eq!(opts[1].key(), Some('d'));
        assert_eq!(opts[2].name(), "browser");
        assert_eq!(opts[2].key(), Some('2'));
    }

    #[test]
    fn user_template_named_empty_keeps_its_identity() {
        use crate::config::Template;

        let mut config = default_test_config();
        config.templates = vec![Template {
            name: "Empty".to_string(),
            programs: vec!["code".to_string()],
            key: Some('2'),
            variables: Vec::new(),
            on_create: vec!["notify-send hi".to_string()],
            title: None,
            cwd: None,
        }];

        let opts = build_template_options(&config);

        assert_eq!(opts[0].0.as_ref().map(|t| &t.name), None);
        assert_eq!(opts[1].0.as_ref().unwrap().name, "Empty");
    }

    #[test]
    fn build_template_options_no_default_programs() {
        use crate::config::Template;

        let mut config = default_test_config();
        config.templates = vec![Template {
            name: "dev".to_string(),
            programs: vec!["code".to_string()],
            key: Some('2'),
            variables: Vec::new(),
            on_create: Vec::new(),
            title: None,
            cwd: None,
        }];

        let opts = build_template_options(&config);

        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].name(), "Empty");
        assert!(opts[0].programs(&config).is_empty());
    }
}
