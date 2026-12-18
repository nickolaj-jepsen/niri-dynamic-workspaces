use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use gtk4::CssProvider;

use crate::config::Theme;

/// Above the structural stylesheet and the scaled metrics.
const PRIORITY_BUILTIN_THEME: u32 = gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 2;
/// Above ~/.config/gtk-4.0/gtk.css, which GTK loads at user priority.
const PRIORITY_THEME_FILE: u32 = gtk4::STYLE_PROVIDER_PRIORITY_USER + 1;

thread_local! {
    static THEME_PROVIDER: RefCell<Option<CssProvider>> = const { RefCell::new(None) };
}

/// Register the stylesheets every theme builds on.
pub fn install_base(display: &gdk4::Display) {
    add(
        display,
        &from_data(include_str!("../../themes/gtk-fallback.css")),
        gtk4::STYLE_PROVIDER_PRIORITY_FALLBACK,
    );
    add(
        display,
        &from_data(concat!(
            include_str!("../../style.css"),
            include_str!("../../themes/gtk-primaries.css")
        )),
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Replace the active theme. Files are re-read each call, so edits apply on the next open.
///
/// Returns the theme file's problems, which are also printed to stderr.
pub(super) fn apply(theme: &Theme) -> Vec<String> {
    let Some(display) = gdk4::Display::default() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let (provider, priority) = match theme {
        Theme::Builtin(builtin) => (from_data(builtin.css), PRIORITY_BUILTIN_THEME),
        Theme::File(path) => {
            let Some(provider) = from_file(path, &mut warnings) else {
                apply(&Theme::default());
                return warnings;
            };
            (provider, PRIORITY_THEME_FILE)
        }
    };
    THEME_PROVIDER.with(|cell| {
        if let Some(old) = cell.borrow_mut().replace(provider.clone()) {
            gtk4::style_context_remove_provider_for_display(&display, &old);
        }
    });
    add(&display, &provider, priority);
    warnings
}

/// Load a theme file, adding CSS errors to `warnings` and stderr; `None`
/// only when it cannot be read.
fn from_file(path: &Path, warnings: &mut Vec<String>) -> Option<CssProvider> {
    if let Err(e) = std::fs::metadata(path) {
        warn(
            warnings,
            &format!(
                "could not read {}: {e}, using the gtk theme",
                path.display()
            ),
        );
        return None;
    }
    let provider = CssProvider::new();
    let parse_errors = Rc::new(RefCell::new(Vec::new()));
    let sink = parse_errors.clone();
    provider.connect_parsing_error(move |_, section, error| {
        warn(
            &mut sink.borrow_mut(),
            &format!("{}: {}", section.to_str(), error.message()),
        );
    });
    // Parsing is synchronous, so every error has been reported once this returns.
    provider.load_from_path(path);
    warnings.append(&mut parse_errors.borrow_mut());
    Some(provider)
}

/// Print a theme warning (render-lib.sh greps the prefix) and keep it.
fn warn(warnings: &mut Vec<String>, message: &str) {
    let warning = format!("theme warning: {message}");
    eprintln!("{warning}");
    warnings.push(warning);
}

fn from_data(css: &str) -> CssProvider {
    let provider = CssProvider::new();
    provider.load_from_string(css);
    provider
}

fn add(display: &gdk4::Display, provider: &CssProvider, priority: u32) {
    gtk4::style_context_add_provider_for_display(display, provider, priority);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::config::BUILTIN_THEMES;

    /// WCAG's minimum for large text and controls; several palettes cannot
    /// reach its 4.5 for small text with their own colours.
    const MIN_CONTRAST: f64 = 3.0;

    type Declarations = HashMap<String, String>;
    /// Red, green, blue and alpha, from 0 to 1.
    type Rgba = [f64; 4];

    /// Every rule of `css`, under each of its selectors.
    fn parse_rules(css: &str) -> HashMap<String, Declarations> {
        let mut text = String::new();
        let mut rest = css;
        while let Some((before, comment)) = rest.split_once("/*") {
            text.push_str(before);
            rest = comment.split_once("*/").expect("closed comment").1;
        }
        text.push_str(rest);

        let mut rules: HashMap<String, Declarations> = HashMap::new();
        for rule in text.split_terminator('}') {
            let Some((selectors, body)) = rule.split_once('{') else {
                continue;
            };
            for selector in selectors.split(',') {
                let declarations = rules.entry(selector.trim().to_owned()).or_default();
                declarations.extend(
                    body.split(';')
                        .filter_map(|d| d.split_once(':'))
                        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned())),
                );
            }
        }
        rules
    }

    /// Split a function's arguments at the commas outside nested ones.
    fn arguments(args: &str) -> Vec<&str> {
        let mut depth = 0;
        args.split(|c| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            c == ',' && depth == 0
        })
        .map(str::trim)
        .collect()
    }

    /// Evaluate the colour notations that style.css and the palettes use.
    fn color(value: &str, vars: &Declarations) -> Rgba {
        if value == "transparent" {
            return [0.0; 4];
        }
        if let Some(hex) = value.strip_prefix('#') {
            assert_eq!(hex.len(), 6, "{value}");
            let channel = |i| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
            return [channel(0), channel(2), channel(4), 1.0];
        }
        let (function, args) = value
            .strip_suffix(')')
            .and_then(|call| call.split_once('('))
            .unwrap_or_else(|| panic!("unsupported colour '{value}'"));
        match (function, arguments(args).as_slice()) {
            ("var", [name]) => color(&vars[*name], vars),
            ("rgba", [r, g, b, a]) => {
                let number = |s: &str| s.parse::<f64>().unwrap();
                [
                    number(r) / 255.0,
                    number(g) / 255.0,
                    number(b) / 255.0,
                    number(a),
                ]
            }
            ("color-mix", ["in srgb", first, second]) => {
                let (first, share) = first.rsplit_once(' ').unwrap();
                let share = share.strip_suffix('%').unwrap().parse::<f64>().unwrap() / 100.0;
                let (a, b) = (color(first, vars), color(second, vars));
                let alpha = a[3] * share + b[3] * (1.0 - share);
                let mix = |i| (a[i] * a[3] * share + b[i] * b[3] * (1.0 - share)) / alpha;
                [mix(0), mix(1), mix(2), alpha]
            }
            _ => panic!("unsupported colour '{value}'"),
        }
    }

    /// `top` drawn over the opaque `bottom`.
    fn over(top: Rgba, bottom: Rgba) -> Rgba {
        let mix = |i| top[i] * top[3] + bottom[i] * (1.0 - top[3]);
        [mix(0), mix(1), mix(2), 1.0]
    }

    /// WCAG 2 contrast ratio of two opaque colours.
    fn contrast(a: Rgba, b: Rgba) -> f64 {
        let luminance = |c: Rgba| {
            let linear = |v: f64| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2])
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// The contrast of the last of `elements` against what is under it. Each
    /// lists the selectors that match it, in cascade order, outermost first.
    fn text_contrast(
        rules: &HashMap<String, Declarations>,
        vars: &Declarations,
        elements: &[&[&str]],
    ) -> f64 {
        // The desktop behind the backdrop is unknown, so take it for opaque.
        let mut background = color("var(--bg)", vars);
        let mut text = color(&rules["window"]["color"], vars);
        let mut opacity = 1.0;
        for selectors in elements {
            let mut declared = Declarations::new();
            for selector in *selectors {
                let rule = rules.get(*selector);
                declared.extend(
                    rule.unwrap_or_else(|| panic!("style.css has no rule for '{selector}'"))
                        .clone(),
                );
            }
            if let Some(value) = declared.get("background-color") {
                background = over(color(value, vars), background);
            }
            if let Some(value) = declared.get("color") {
                text = color(value, vars);
            }
            opacity = declared.get("opacity").map_or(1.0, |o| o.parse().unwrap());
        }
        text[3] *= opacity;
        contrast(over(text, background), background)
    }

    #[test]
    fn dimmed_and_tinted_text_is_readable_in_every_fixed_palette() {
        let rules = parse_rules(include_str!("../../style.css"));
        let card = ".workspace-card";
        let mut texts: Vec<Vec<Vec<&str>>> = vec![
            vec![vec![".backdrop"], vec![".hint"]],
            vec![vec![".mode-tabs"], vec![".mode-tab"]],
            vec![
                vec![".mode-tabs"],
                vec![".mode-tab", ".mode-tab.active.switch"],
            ],
            vec![
                vec![".mode-tabs"],
                vec![".mode-tab", ".mode-tab.active.delete"],
            ],
            vec![vec![".template-option"], vec![".template-programs"]],
            vec![
                vec![".template-option", ".template-option.selected"],
                vec![
                    ".template-programs",
                    ".template-option.selected .template-programs",
                ],
            ],
            vec![vec![".variable-row"], vec![".variable-label"]],
            vec![vec![".variable-row"], vec![".fuzzy-more"]],
            vec![
                vec![".variable-row"],
                vec![".fuzzy-option", ".fuzzy-option.selected"],
            ],
            vec![
                vec![".variable-row"],
                vec![".variable-entry"],
                vec![".variable-entry > text > placeholder"],
            ],
        ];
        for label in [".card-name", ".card-app", ".card-output"] {
            texts.push(vec![vec![card], vec![label]]);
            for (filled, undimmed) in [
                (".workspace-card.focused", ".workspace-card.focused label"),
                (".workspace-card.urgent", ".workspace-card.urgent label"),
                (".workspace-card.confirm", ".workspace-card.confirm label"),
            ] {
                texts.push(vec![vec![card, filled], vec![label, undimmed]]);
            }
        }

        let mut failures = Vec::new();
        // gtk takes its colours from the GTK theme.
        for theme in BUILTIN_THEMES.iter().filter(|theme| theme.name != "gtk") {
            let mut vars = rules["window"].clone();
            vars.extend(parse_rules(theme.css).remove("window").unwrap());
            for text in &texts {
                let elements: Vec<&[&str]> = text.iter().map(Vec::as_slice).collect();
                let ratio = text_contrast(&rules, &vars, &elements);
                if ratio < MIN_CONTRAST {
                    failures.push(format!("{}: {ratio:.2} for {text:?}", theme.name));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn contrast_matches_wcag() {
        let vars = Declarations::new();
        let ratio = |a, b| contrast(color(a, &vars), color(b, &vars));
        assert!((ratio("#000000", "#ffffff") - 21.0).abs() < 1e-9);
        assert!((ratio("#767676", "#ffffff") - 4.54).abs() < 0.01);
        let faded = over(
            color("color-mix(in srgb, #000000 50%, transparent)", &vars),
            color("#ffffff", &vars),
        );
        assert!((faded[0] - 0.5).abs() < 1e-9);
    }
}
