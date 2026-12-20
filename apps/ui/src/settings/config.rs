pub(crate) mod file;

use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Select, Switch, TextArea, TextInput};
use std::collections::HashMap;

use self::file::{Changes, Field, Kind, OpenWith};
use crate::app::AppState;
use crate::connection::ConfigView;
use crate::ds::{SPACE_4, SPACE_8, group, setting_row};

#[derive(Default)]
pub struct ConfigPage {
    /// The connection generation it was asked on; a reconnect may be another daemon.
    pub asked: Option<u64>,
    view: Option<ConfigView>,
    pub error: Option<String>,
    /// A `ReloadConfig` was sent and has not answered.
    pub reloading: bool,
    inputs: HashMap<String, TextEdit>,
    categories: Vec<&'static str>,
    category: String,
    picker: Option<String>,
}

const RUNNING: &str = "Effective configuration";

fn category(key: &str) -> &'static str {
    match key.split('.').next().unwrap_or_default() {
        "terminal" | "sessions" => "Terminal & sessions",
        "worktrees" => "Worktrees",
        "git" | "github" => "Git & GitHub",
        "commit_message" => "Commit messages",
        "review" => "Review",
        "pull_requests" => "Pull requests",
        "editor" => "Editor",
        "definitions" => "Go to definition",
        "lsp" => "Language servers",
        "daemon" => "Daemon",
        "orchestration" => "Orchestration",
        _ => "Other",
    }
}

impl ConfigPage {
    pub fn receive(&mut self, result: Result<Box<ConfigView>, String>) {
        self.reloading = false;
        self.picker = None;
        self.categories.clear();
        match result {
            Ok(view) => {
                self.error = None;
                if let Ok(file) = &view.file {
                    for field in &file.fields {
                        let section = category(&field.key);
                        if !self.categories.contains(&section) {
                            self.categories.push(section);
                        }
                    }
                }
                self.categories.push(RUNNING);
                self.view = Some(*view);
            }
            Err(error) => {
                self.error = Some(error);
                self.view = None;
            }
        }
        self.discard();
    }

    fn discard(&mut self) {
        self.inputs.clear();
        if let Some(Ok(file)) = self.view.as_ref().map(|v| &v.file) {
            for field in &file.fields {
                self.inputs
                    .insert(field.key.clone(), TextEdit::new(field.value.clone()));
            }
        }
    }

    pub fn focused(&self) -> bool {
        self.inputs.values().any(|edit| edit.focused) || self.picker.is_some()
    }

    fn edited(&self, field: &Field) -> bool {
        self.inputs[&field.key].text != field.value
    }

    fn changes(&self) -> Result<Changes, String> {
        let view = self.view.as_ref().ok_or("Configuration unavailable")?;
        let file = view.file.as_ref().map_err(Clone::clone)?;
        let mut edits = Vec::new();
        for field in file.fields.iter().filter(|f| self.edited(f)) {
            edits.push((
                field.key.clone(),
                field.parse(&self.inputs[&field.key].text)?,
            ));
        }
        Ok(Changes {
            path: view.path.clone(),
            revision: file.revision,
            edits,
        })
    }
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

pub fn section(s: &AppState, k: &Kit, layer: &mut Vec<El>) -> El {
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
    let fields = view
        .file
        .as_ref()
        .map_or(&[][..], |file| file.fields.as_slice());
    let dirty = fields.iter().filter(|f| page.edited(f)).count();
    let small = |label: &str| {
        Button::new(label.to_owned())
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
    };
    let open = |label: &str, target| {
        let path = view.path.clone();
        small(label)
            .on_press(move |s: &mut AppState| {
                if let Some(connection) = &s.connection
                    && let Err(error) = connection.open_config(path.clone(), target)
                {
                    s.toasts.danger("Could not open config.toml", error);
                }
            })
            .build(k)
    };
    let file = group("config-file", "config.toml", None)
        .action(
            small(if page.reloading {
                "Reloading…"
            } else {
                "Reload"
            })
            .disabled(page.reloading || dirty > 0)
            .on_press(|s: &mut AppState| reload(s, None))
            .build(k)
            .key("config-reload"),
        )
        .child(
            row()
                .w_full()
                .gap(SPACE_4)
                .items_center()
                .child(
                    text(view.path.display().to_string())
                        .font(k.ty.mono)
                        .color(k.c.text_muted)
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate(),
                )
                .child(open("Show in Finder", OpenWith::Finder).key("config-finder"))
                .child(open("Open in editor", OpenWith::Editor).key("config-open")),
        )
        .build(k);
    let mut body = col().key("config-page").w_full().gap(SPACE_8).child(file);
    if let Err(error) = &view.file {
        body = body.child(
            text(error.clone())
                .role("status")
                .font(k.ty.ui)
                .color(k.c.warning.fg)
                .wrap(),
        );
    }
    let categories = &page.categories;
    let active = categories
        .iter()
        .copied()
        .find(|c| *c == page.category)
        .unwrap_or(categories[0]);
    let mut bar = row()
        .w_full()
        .gap(SPACE_4)
        .items_center()
        .child(
            picker(
                page,
                "category",
                "Configuration section",
                active,
                categories,
            )
            .on_choose(|s: &mut AppState, name, _| {
                s.settings.config.picker = None;
                s.settings.config.category = name.to_owned();
            })
            .build(k, layer),
        )
        .child(rune::el().grow(1.0));
    if dirty > 0 {
        bar = bar.child(
            small("Discard")
                .disabled(page.reloading)
                .on_press(|s: &mut AppState| s.settings.config.discard())
                .build(k)
                .key("config-discard"),
        );
    }
    let save = Button::new(if dirty > 0 {
        format!("Save changes ({dirty})")
    } else {
        "Save changes".into()
    })
    .variant(ButtonVariant::Submit)
    .control_size(ControlSize::Small)
    .disabled(page.reloading || dirty == 0)
    .on_press(|s: &mut AppState| match s.settings.config.changes() {
        Ok(changes) => reload(s, Some(changes)),
        Err(error) => s.toasts.danger("Configuration not saved", error),
    })
    .build(k)
    .key("config-save");
    body = body.child(bar.child(save));
    if active == RUNNING {
        return body.child(
            group(
                "config-effective",
                RUNNING,
                Some("Values in use by the daemon, including defaults."),
            )
            .child(block(k, "config-toml", &view.toml))
            .build(k),
        );
    }
    let rows = fields
        .iter()
        .filter(|field| category(&field.key) == active)
        .map(|field| control(s, k, layer, field));
    body = body.child(crate::ds::card(k, "config-fields", rows.collect()));
    if active == "Pull requests" {
        body = body.child(
            group(
                "config-pr-prompt",
                "Active pull request prompt",
                Some("Open PR uses the built-in prompt when the system prompt is empty."),
            )
            .child(block(k, "config-pr-prompt-text", &view.pull_request_prompt))
            .build(k),
        );
    }
    body
}

fn picker(page: &ConfigPage, key: &str, label: &str, value: &str, options: &[&str]) -> Select {
    let id = format!("config-{key}");
    Select::new(&id, options)
        .label(label)
        .current(Some(value))
        .width(216.0)
        .disabled(page.reloading)
        .open(page.picker.as_ref() == Some(&id))
        .on_toggle(move |s: &mut AppState| s.settings.config.picker = Some(id.clone()))
        .on_close(|s: &mut AppState| s.settings.config.picker = None)
}

fn label(key: &str) -> String {
    let title = match key {
        "sessions.term" => "Terminal type (TERM)",
        "sessions.terminfo_dir" => "Terminfo directory",
        "sessions.persist_history" => "Keep session history",
        "sessions.idle_stop_attached" => "Stop idle sessions even when open",
        "sessions.idle_include_shells" => "Apply idle rules to shells",
        "sessions.idle_warn_after_secs" => "Warn after inactivity (seconds)",
        "sessions.idle_stop_after_secs" => "Stop after inactivity (seconds)",
        "sessions.long_running_warn_after_secs" => "Warn after session age (seconds)",
        "github.include_all_repos" => "Include all repositories",
        "github.refresh_secs" => "Refresh pull requests (seconds)",
        "review.kb_enabled" => "Use the knowledge base",
        "review.cross_repo_enabled" => "Cross-repository reviews",
        "orchestration.mcp" => "Enable MCP tools",
        "definitions.scip" => "SCIP indexes",
        _ => {
            let mut name = key
                .rsplit('.')
                .next()
                .unwrap_or_default()
                .replace('_', " ")
                .replace(" secs", " (seconds)")
                .replace(" ms", " (ms)");
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            return name;
        }
    };
    title.to_owned()
}

fn control(s: &AppState, k: &Kit, layer: &mut Vec<El>, field: &Field) -> El {
    let page = &s.settings.config;
    let key = field.key.as_str();
    let input = &page.inputs[key];
    let title = label(key);
    let hint = if page.edited(field) {
        Some("Unsaved change")
    } else if field.pending {
        Some("Saved on disk. Reload or restart to apply.")
    } else {
        match key {
            "sessions.shell" => Some("Leave blank to use your default shell."),
            "sessions.login_shell" => Some("Load your login profile when starting a shell."),
            "sessions.persist_history" => Some("Keep session entries across daemon restarts."),
            "sessions.idle_stop_after_secs" => Some("0 keeps idle sessions running."),
            "sessions.idle_warn_after_secs" | "sessions.long_running_warn_after_secs" => {
                Some("0 turns off this warning.")
            }
            "commit_message.model" => {
                Some("Empty: Claude Haiku 5.5, or the model OpenCode last used, at low effort.")
            }
            "github.refresh_secs" => Some("0 turns off automatic refresh."),
            "github.include_all_repos" => {
                Some("Include your pull requests outside Forge projects.")
            }
            "lsp.enabled" => Some("Language servers may run project build scripts."),
            "editor.surface" => {
                Some("Use dom for the integrated editor or cells for the terminal interface.")
            }
            _ => None,
        }
    };
    let id = format!("config-{key}");
    let name = key.to_owned();
    let providers: Vec<_>;
    let options: &[&str] = match key {
        "daemon.log_level" => &["trace", "debug", "info", "warn", "error"],
        "editor.surface" => &["dom", "cells"],
        "orchestration.cross_profile" => &["off", "read", "full"],
        "orchestration.agent_may_integrate" => &["none", "pr", "merge"],
        "review.reviewers" => &["1", "2", "3", "4", "5", "6", "7", "8"],
        "review.provider" => {
            providers = s
                .store
                .iter()
                .flat_map(|store| &store.providers)
                .filter(|p| p.descriptor.structured_review.is_some())
                .map(|p| p.descriptor.id.as_str())
                .collect();
            &providers
        }
        "commit_message.provider" => {
            providers = s
                .store
                .iter()
                .flat_map(|store| &store.providers)
                .filter(|p| p.descriptor.capabilities.supports_commit_message)
                .map(|p| p.descriptor.id.as_str())
                .collect();
            &providers
        }
        _ => &[],
    };
    let widget = if !options.is_empty() {
        picker(page, key, &title, &input.text, options)
            .on_choose(move |s: &mut AppState, value, _| {
                s.settings.config.picker = None;
                s.settings
                    .config
                    .inputs
                    .insert(name.clone(), TextEdit::new(value));
            })
            .build(k, layer)
    } else if field.kind == Kind::Toggle {
        let checked = input.text == "true";
        Switch::new(checked)
            .label(&title)
            .disabled(page.reloading)
            .on_toggle(move |s: &mut AppState| {
                s.settings
                    .config
                    .inputs
                    .insert(name.clone(), TextEdit::new((!checked).to_string()));
            })
            .build(k)
            .key(id)
    } else if matches!(
        key,
        "pull_requests.system_prompt" | "review.instructions" | "worktrees.setup_script"
    ) || field.value.contains('\n')
    {
        return col()
            .w_full()
            .gap(SPACE_4)
            .child(setting_row(k, &title, hint, rune::el()))
            .child(
                TextArea::new(input)
                    .label(title)
                    .spellcheck(false)
                    .disabled(page.reloading)
                    .on_edit(move |s: &mut AppState| {
                        s.settings
                            .config
                            .inputs
                            .entry(name.clone())
                            .or_insert_with(|| TextEdit::new(""))
                    })
                    .build(k)
                    .key(id)
                    .w_full()
                    .h(112.0),
            );
    } else {
        TextInput::new(input)
            .label(&title)
            .spellcheck(false)
            .disabled(page.reloading)
            .on_edit(move |s: &mut AppState| {
                s.settings
                    .config
                    .inputs
                    .entry(name.clone())
                    .or_insert_with(|| TextEdit::new(""))
            })
            .build(k)
            .key(id)
            .w(if field.kind == Kind::Number {
                110.0
            } else {
                240.0
            })
    };
    setting_row(k, &title, hint, widget)
}

fn reload(s: &mut AppState, changes: Option<Changes>) {
    let sent = s
        .connection
        .as_ref()
        .ok_or_else(|| "Not connected to the daemon.".to_string())
        .and_then(|connection| connection.reload_config(s.generation, changes));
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

    fn load_page(path: &std::path::Path, effective: &str) -> ConfigPage {
        let mut page = ConfigPage::default();
        page.receive(Ok(Box::new(ConfigView {
            path: path.into(),
            file: file::Snapshot::load(path, effective),
            toml: effective.into(),
            pull_request_prompt: String::new(),
        })));
        page
    }

    #[test]
    fn editing_keeps_comments_pending_settings_and_hidden_server_options() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let source = "# personal\n[sessions]\npersist_history = true\nlogin_shell = true # login\n\n[lsp.servers.test]\nsettings = { token = 'private' }\n";
        std::fs::write(&path, source).expect("source");
        let effective = "[sessions]\npersist_history = false\nlogin_shell = true\nkill_grace_ms = 3000\n[lsp.servers.test]\nsettings = '<hidden>'\n";
        let mut page = load_page(&path, effective);
        assert_eq!(page.inputs["sessions.persist_history"].text, "true");
        assert_eq!(page.inputs.len(), 3);
        page.inputs
            .insert("sessions.login_shell".into(), TextEdit::new("false"));
        page.changes().expect("edits").save().expect("save");
        assert_eq!(
            std::fs::read_to_string(path).expect("saved"),
            source.replace("true # login", "false # login")
        );
    }

    #[test]
    fn first_save_validates_numbers_and_a_stale_form_cannot_overwrite_the_editor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut page = load_page(
            &path,
            "[terminal]\nscrollback_lines = 10000\n[daemon]\nlog_level = 'info'\n",
        );
        page.inputs
            .insert("terminal.scrollback_lines".into(), TextEdit::new("-1"));
        assert!(page.changes().is_err());
        assert!(!path.exists());
        page.inputs
            .insert("terminal.scrollback_lines".into(), TextEdit::new("4000"));
        page.inputs
            .insert("daemon.log_level".into(), TextEdit::new("debug"));
        page.changes().expect("edits").save().expect("first save");
        let saved = std::fs::read_to_string(&path)
            .expect("saved")
            .parse::<toml_edit::DocumentMut>()
            .expect("valid TOML");
        assert_eq!(
            saved["terminal"]["scrollback_lines"].as_integer(),
            Some(4000)
        );
        assert_eq!(saved["daemon"]["log_level"].as_str(), Some("debug"));
        std::fs::write(&path, "# from editor").expect("other edit");
        assert!(page.changes().expect("edits").save().is_err());
        assert_eq!(
            std::fs::read_to_string(path).expect("saved"),
            "# from editor"
        );
    }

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
