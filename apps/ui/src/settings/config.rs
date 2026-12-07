//! Settings › Configuration: what the daemon is running with from `config.toml`,
//! read once per connection and again after Reload. The file is edited elsewhere.

use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

use crate::app::AppState;
use crate::connection::ConfigView;

#[derive(Default)]
pub struct ConfigPage {
    /// The connection generation it was asked on; a reconnect may be another daemon.
    pub asked: Option<u64>,
    pub view: Option<ConfigView>,
    pub error: Option<String>,
    /// A `ReloadConfig` was sent and has not answered.
    pub reloading: bool,
}

/// Changed keys a toast names before it counts the rest.
const NAMED_KEYS: usize = 4;

/// A reload's toast: its title, and the keys that changed or wait for a restart.
#[must_use]
pub fn reload_summary(changed: &[String], restart_required: &[String]) -> (String, Option<String>) {
    if changed.is_empty() {
        return ("Configuration reloaded: nothing changed".into(), None);
    }
    let applied: Vec<&String> = changed
        .iter()
        .filter(|key| !restart_required.contains(key))
        .collect();
    let mut lines = Vec::new();
    if !applied.is_empty() {
        lines.push(format!("Applied: {}", named(&applied)));
    }
    if !restart_required.is_empty() {
        let waiting: Vec<&String> = restart_required.iter().collect();
        lines.push(format!("After a restart: {}", named(&waiting)));
    }
    ("Configuration reloaded".into(), Some(lines.join("\n")))
}

fn named(keys: &[&String]) -> String {
    let mut text = keys
        .iter()
        .take(NAMED_KEYS)
        .map(|key| key.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if keys.len() > NAMED_KEYS {
        text.push_str(&format!(" and {} more", keys.len() - NAMED_KEYS));
    }
    text
}

pub fn section(s: &AppState, k: &Kit) -> El {
    let page = &s.settings.config;
    let Some(view) = &page.view else {
        let words = page
            .error
            .clone()
            .unwrap_or_else(|| "Reading the configuration…".into());
        return text(words)
            .key("config-status")
            .role("status")
            .font(k.ty.small)
            .color(if page.error.is_some() {
                k.c.warning.fg
            } else {
                k.c.text_faint
            });
    };
    let path = view.path.clone();
    let file = super::group(
        "config-file",
        "File",
        Some(
            "Edit it in any editor, then Reload. What the daemon reads only while it starts \
             (language servers, definitions, the pull-request refresh timer, the shell, \
             orchestration limits) keeps its value until a restart, and Reload names it.",
        ),
    )
    .child(
        row()
            .w_full()
            .gap(crate::ds::SPACE_4)
            .items_center()
            .child(
                text(view.path.display().to_string())
                    .font(k.ty.mono)
                    .color(k.c.text_muted)
                    .grow(1.0)
                    .truncate(),
            )
            .child(
                Button::new("Open")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Small)
                    .on_press(move |_s: &mut AppState| crate::storage::reveal(&path))
                    .build(k)
                    .key("config-open"),
            )
            .child(
                Button::new(if page.reloading {
                    "Reloading…"
                } else {
                    "Reload"
                })
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .disabled(page.reloading)
                .on_press(reload)
                .build(k)
                .key("config-reload"),
            ),
    )
    .build(k);
    let prompt = super::group(
        "config-pr-prompt",
        "Pull request prompt",
        Some(
            "What the background agent behind Open PR is told, from [pull_requests] \
             system_prompt; the built-in text while that is empty. The hand-over to Forge is \
             always appended.",
        ),
    )
    .child(block(k, "config-pr-prompt-text", &view.pull_request_prompt))
    .build(k);
    let effective = super::group(
        "config-effective",
        "Effective configuration",
        Some("Every key with the value in force, defaults included."),
    )
    .child(block(k, "config-toml", &view.toml))
    .build(k);
    col()
        .key("config-page")
        .w_full()
        .gap(crate::ds::SPACE_8)
        .child(file)
        .child(prompt)
        .child(effective)
}

fn reload(s: &mut AppState) {
    let sent = s
        .connection
        .as_ref()
        .ok_or_else(|| "Not connected to the daemon.".to_string())
        .and_then(|connection| connection.reload_config(s.generation));
    match sent {
        Ok(()) => s.settings.config.reloading = true,
        Err(error) => s.toasts.danger("Configuration not reloaded", error),
    }
}

fn block(k: &Kit, key: &str, body: &str) -> El {
    col().key(key.to_string()).w_full().child(
        text(body.to_string())
            .font(k.ty.mono)
            .color(k.c.text_muted)
            .wrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn a_reload_says_what_it_applied_and_what_waits_for_a_restart() {
        assert_eq!(
            reload_summary(&[], &[]),
            ("Configuration reloaded: nothing changed".into(), None)
        );
        let changed = keys(&["lsp.enabled", "orchestration.cross_profile"]);
        let (title, detail) = reload_summary(&changed, &keys(&["lsp.enabled"]));
        assert_eq!(title, "Configuration reloaded");
        assert_eq!(
            detail.as_deref(),
            Some("Applied: orchestration.cross_profile\nAfter a restart: lsp.enabled")
        );
        let many = keys(&["a", "b", "c", "d", "e", "f"]);
        let (_, detail) = reload_summary(&many, &[]);
        assert_eq!(detail.as_deref(), Some("Applied: a, b, c, d and 2 more"));
    }
}
