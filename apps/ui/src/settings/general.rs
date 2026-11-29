//! Settings › General: what is running, where its
//! configuration lives, and the daemon's controls.

use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, SegmentedControl};

use super::{group, notice, setting_row};
use crate::app::{AppState, LinkStatus};
use crate::updates::{APP_VERSION, UpdateKind, UpdateState};

fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// What a factory reset takes, as its confirmation counts it.
#[must_use]
pub fn reset_description(projects: usize, live: usize, worktrees: usize) -> String {
    format!(
        "{}, {}, and {} managed by Forge Node will be removed. Dirty managed worktrees are \
         deleted. Forge Node then reconnects as a fresh install.",
        plural(projects, "project"),
        plural(live, "live session"),
        plural(worktrees, "worktree"),
    )
}

fn fact(k: &Kit, name: &str, value: String) -> El {
    setting_row(k, name, None, crate::ds::setting_value(k, value))
}

fn path_line(k: &Kit, name: &str, note: &str, value: Option<String>, reveal: Option<El>) -> El {
    let words = col()
        .gap(crate::ds::SPACE_2)
        .grow(1.0)
        .min_w(0.0)
        .child(
            row()
                .gap(crate::ds::SPACE_4)
                .items_center()
                .child(
                    text(name.to_string())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                )
                .child(text(note.to_string()).font(k.ty.ui).color(k.c.text_muted)),
        )
        .child(
            text(value.unwrap_or_else(|| "unavailable until the daemon answers".into()))
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .truncate()
                .min_w(0.0),
        );
    row()
        .w_full()
        .gap(crate::ds::SPACE_6)
        .items_center()
        .child(words)
        .children(reveal)
}

fn button(
    k: &Kit,
    label: &str,
    key: &str,
    variant: ButtonVariant,
    press: impl Fn(&mut AppState) + 'static,
) -> El {
    Button::new(label.to_string())
        .variant(variant)
        .control_size(ControlSize::Small)
        .on_press(press)
        .build(k)
        .key(key.to_string())
}

pub fn section(s: &AppState, k: &Kit) -> El {
    let (live, total, projects, checkouts) = s.store.as_ref().map_or((0, 0, 0, 0), |store| {
        (
            store
                .sessions
                .iter()
                .filter(|session| session.state.is_active())
                .count(),
            store.sessions.len(),
            store.projects.len(),
            store.workspaces.len(),
        )
    });
    let overview = group("general-overview", "Overview", None)
        .child(fact(k, "Version", format!("forge-ui v{APP_VERSION}")))
        .child(fact(k, "Sessions", format!("{live} live of {total}")))
        .child(fact(
            k,
            "Projects",
            format!("{projects} in {}", plural(checkouts, "checkout")),
        ))
        .child(fact(
            k,
            "Terminal",
            match s.terminal.shared.measured() {
                Some((cols, rows)) => format!(
                    "{cols} × {rows} · p95 {}",
                    s.metrics.frame_p95().map_or_else(
                        || "not measured".to_string(),
                        |ms| format!("{ms:.1} ms/frame"),
                    )
                ),
                None => "not measured yet".to_string(),
            },
        ))
        .build(k);

    let paths = s.storage.paths.as_ref().map(|(paths, _)| paths);
    let config_dir =
        paths.and_then(|paths| paths.config_file.parent().map(|dir| dir.to_path_buf()));
    let logs = paths.map(|paths| paths.logs.clone());
    let reveal_config = config_dir.map(|dir| {
        button(
            k,
            "Reveal",
            "general-reveal-config",
            ButtonVariant::Outline,
            move |_s| crate::storage::reveal(&dir),
        )
    });
    let reveal_logs = logs.clone().map(|dir| {
        button(
            k,
            "Reveal",
            "general-reveal-logs",
            ButtonVariant::Outline,
            move |_s| crate::storage::reveal(&dir),
        )
    });
    let swipe = crate::pages::SidebarSwipe::read(s.pref(crate::pages::SIDEBAR_SWIPE_KEY));
    let labels: Vec<&str> = crate::pages::SidebarSwipe::ALL
        .iter()
        .map(|choice| choice.label())
        .collect();
    let gestures = group("general-gestures", "Trackpad", None).child(setting_row(
        k,
        "Sidebar swipe",
        Some("Two fingers sideways over a terminal or an editor show or hide the sidebar."),
        SegmentedControl::new(
            &labels,
            crate::pages::SidebarSwipe::ALL
                .iter()
                .position(|choice| *choice == swipe),
        )
        .label("Sidebar swipe")
        .fit()
        .on_pick(|s: &mut AppState, index: usize, _tx| {
            if let Some(choice) = crate::pages::SidebarSwipe::ALL.get(index) {
                s.write_pref(crate::pages::SIDEBAR_SWIPE_KEY, choice.value());
            }
        })
        .build(k)
        .key("general-sidebar-swipe"),
    ));
    let config = group(
        "general-config",
        "Configuration & logs",
        Some("Edit config.toml in your editor, then restart Forge Node to apply changes."),
    )
    .child(path_line(
        k,
        "config.toml",
        "terminal, sessions, worktrees, daemon",
        paths.map(|paths| paths.config_file.display().to_string()),
        reveal_config,
    ))
    .child(path_line(
        k,
        "logs",
        "daemon.<date>.log, last 5 days",
        logs.map(|dir| dir.display().to_string()),
        reveal_logs,
    ))
    .build(k);

    let (dot, title) = match s.status {
        LinkStatus::Connected => (k.c.success.icon, "Connected"),
        LinkStatus::Connecting => (k.c.icon_faint, "Connecting…"),
        LinkStatus::Reconnecting => (k.c.danger.icon, "Disconnected"),
    };
    let status = row()
        .key("daemon-status")
        .role("status")
        .label(format!("{title}: {}", s.status_detail))
        .w_full()
        .gap(crate::ds::SPACE_4)
        .items_center()
        .child(el().size(8.0, 8.0).radius(k.radius.sm).fill(dot))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(crate::ds::SPACE_2)
                .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
                .child(
                    text(s.status_detail.clone())
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        );
    let daemon = group(
        "general-daemon",
        "Daemon",
        Some("The daemon owns every PTY, so stopping it takes all running sessions with it."),
    )
    .child(status)
    .children((s.status == LinkStatus::Reconnecting).then(|| {
        text(
            "Forge Node cannot reach the daemon. If reconnecting does not help, restart it: \
             every running session ends.",
        )
        .key("daemon-unreachable")
        .font(k.ty.ui)
        .color(k.c.text_muted)
        .wrap()
    }))
    .child(daemon_actions(s, k))
    .build(k);

    let danger = group(
        "general-danger",
        "Danger zone",
        Some(
            "Reset Forge Node's own state without modifying your repositories, configuration \
             file, or logs.",
        ),
    )
    .child(setting_row(
        k,
        "Reset to factory defaults",
        Some(
            "Stops every session, forgets all projects and preferences, and force-removes \
             worktrees created by Forge Node. Branches, commits, config.toml and logs stay in \
             place.",
        ),
        button(
            k,
            "Reset Forge Node",
            "general-reset",
            ButtonVariant::Danger,
            |s| s.settings.confirm_reset = true,
        ),
    ))
    .build(k);

    col()
        .key("general")
        .w_full()
        .gap(crate::ds::SPACE_8)
        .child(overview)
        .child(gestures.build(k))
        .child(pull_requests(s, k))
        .child(updates(s, k))
        .child(config)
        .child(daemon)
        .children(notice(s, k))
        .child(danger)
}

fn pull_requests(s: &AppState, k: &Kit) -> El {
    use crate::pr_merge::{self, CO_AUTHOR_CHOICES, METHODS};
    let method = pr_merge::method(s.pref(pr_merge::MERGE_METHOD_KEY));
    let method_labels: Vec<&str> = METHODS.iter().map(|(_, _, label)| *label).collect();
    let methods = SegmentedControl::new(
        &method_labels,
        METHODS.iter().position(|(choice, ..)| *choice == method),
    )
    .label("Merge method")
    .fit()
    .on_pick(|s: &mut AppState, index: usize, _tx| {
        if let Some((_, stored, _)) = METHODS.get(index) {
            s.write_pref(pr_merge::MERGE_METHOD_KEY, stored);
        }
    })
    .build(k)
    .key("general-merge-method");
    let co_authors = pr_merge::co_authors(s.pref(pr_merge::CO_AUTHORS_KEY));
    let co_author_labels: Vec<&str> = CO_AUTHOR_CHOICES
        .iter()
        .map(|(_, _, label)| *label)
        .collect();
    let credits = SegmentedControl::new(
        &co_author_labels,
        CO_AUTHOR_CHOICES
            .iter()
            .position(|(choice, ..)| *choice == co_authors),
    )
    .label("Co-authors in the message")
    .fit()
    .on_pick(|s: &mut AppState, index: usize, _tx| {
        if let Some((_, stored, _)) = CO_AUTHOR_CHOICES.get(index) {
            s.write_pref(pr_merge::CO_AUTHORS_KEY, stored);
        }
    })
    .build(k)
    .key("general-merge-co-authors");
    let delete = pr_merge::delete_branch(s.pref(pr_merge::DELETE_BRANCH_KEY));
    let delete_switch = rune_kit::Switch::new(delete)
        .label("Delete the branch after merging".to_string())
        .hide_label()
        .on_toggle(|s: &mut AppState| {
            let next = !pr_merge::delete_branch(s.pref(pr_merge::DELETE_BRANCH_KEY));
            s.write_pref(pr_merge::DELETE_BRANCH_KEY, super::prefs::flag_value(next));
        })
        .build(k)
        .key("general-merge-delete-branch");
    group(
        "general-pull-requests",
        "Pull requests",
        Some("How Merge… on a pull request asks the host. The message stays editable before it goes."),
    )
    .child(setting_row(
        k,
        "Merge method",
        Some("Squash lands the pull request as one commit titled “Title (#N)”."),
        methods,
    ))
    .child(setting_row(
        k,
        "Co-authors",
        Some("One keeps the most credited co-author, so repeated trailers collapse into a single line."),
        credits,
    ))
    .child(setting_row(
        k,
        "Delete the branch",
        Some("Removes the head branch on the host once merged."),
        delete_switch,
    ))
    .build(k)
}

/// Requests that need an answer from the daemon show only while it is
/// connected; Restart reaches it by signal, so it is always offered.
fn daemon_actions(s: &AppState, k: &Kit) -> El {
    let mut actions = row().gap(crate::ds::SPACE_3).flex_wrap().child(button(
        k,
        "Reconnect",
        "daemon-reconnect",
        ButtonVariant::Outline,
        AppState::request_reconnect,
    ));
    if s.status == LinkStatus::Connected {
        actions = actions
            .child(button(
                k,
                "Reload from the daemon",
                "daemon-reload",
                ButtonVariant::Outline,
                AppState::request_refresh,
            ))
            .child(button(
                k,
                "Stop the daemon",
                "daemon-stop",
                ButtonVariant::Outline,
                |s| s.stop_daemon(false),
            ));
    }
    actions.child(
        Button::new(if s.settings.restarting {
            "Restarting…"
        } else {
            "Restart the daemon"
        })
        .variant(ButtonVariant::Danger)
        .control_size(ControlSize::Small)
        .disabled(s.settings.restarting)
        .on_press(|s: &mut AppState| s.settings.confirm_restart = true)
        .build(k)
        .key("daemon-restart"),
    )
}

fn updates(s: &AppState, k: &Kit) -> El {
    let state = &s.updates.state;
    let (line, detail, busy) = match state {
        UpdateState::Idle => (
            "Not checked yet.".to_string(),
            "Forge Node checks once shortly after launch, then every six hours.".to_string(),
            false,
        ),
        UpdateState::Checking => ("Checking for updates…".to_string(), String::new(), true),
        UpdateState::UpToDate => (
            format!("Forge Node {APP_VERSION} is up to date."),
            "This window and its daemon speak the same protocol.".to_string(),
            false,
        ),
        UpdateState::Available {
            version,
            notes,
            kind,
        } => (
            format!("Version {version} is available."),
            match kind {
                UpdateKind::Soft => notes.clone(),
                UpdateKind::Hard => format!(
                    "{version} replaces the daemon too. This build refuses it in place; download \
                     and run the full installer instead.\n\n{notes}"
                ),
            },
            false,
        ),
        UpdateState::Downloading { percent } => (
            format!("Downloading… {percent}%"),
            "The release is verified before anything is unpacked.".to_string(),
            true,
        ),
        UpdateState::Installing => (
            "Installing and relaunching…".to_string(),
            "The daemon keeps running; the new window reconnects to it.".to_string(),
            true,
        ),
        UpdateState::Failed { message } => (message.clone(), String::new(), false),
    };
    let checking = matches!(
        state,
        UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Installing
    );
    let mut actions = row().gap(crate::ds::SPACE_3);
    if busy {
        actions = actions.child(crate::ui::busy(s, k));
    }
    if !checking {
        actions = actions.child(button(
            k,
            if matches!(state, UpdateState::Idle) {
                "Check for Updates"
            } else {
                "Check again"
            },
            "general-update-check",
            ButtonVariant::Outline,
            |s| s.check_for_updates(true),
        ));
    }
    let installable = s
        .updates
        .pending
        .as_ref()
        .is_some_and(|release| release.kind == UpdateKind::Soft)
        && !checking;
    if installable {
        actions = actions.child(button(
            k,
            "Install and Relaunch",
            "general-update-install",
            ButtonVariant::Submit,
            AppState::install_update,
        ));
    }
    let mut words = col().gap(crate::ds::SPACE_2).grow(1.0).min_w(0.0).child(
        text(line)
            .key("general-update-state")
            .role("status")
            .font(k.ty.ui_medium)
            .color(if matches!(state, UpdateState::Failed { .. }) {
                k.c.warning.fg
            } else {
                k.c.text_base
            })
            .wrap(),
    );
    if !detail.is_empty() {
        words = words.child(text(detail).font(k.ty.ui).color(k.c.text_muted).wrap());
    }
    group(
        "general-updates",
        "Updates",
        Some(
            "Signed with Forge Node's release key. A protocol change is never installed in place.",
        ),
    )
    .child(
        row()
            .key("general-update-row")
            .w_full()
            .gap(crate::ds::SPACE_6)
            .items_center()
            .child(words)
            .child(actions),
    )
    .build(k)
}

impl AppState {
    /// Stops the daemon; `kill_sessions` takes the live sessions down with
    /// it instead of letting the daemon refuse while any run.
    pub fn stop_daemon(&mut self, kill_sessions: bool) {
        if let Some(connection) = &self.connection {
            let _ = connection.stop_daemon(kill_sessions);
        }
    }

    pub fn confirm_restart_daemon(&mut self) {
        self.settings.confirm_restart = false;
        let Some(connection) = &self.connection else {
            return;
        };
        match connection.restart_daemon() {
            Ok(()) => {
                self.settings.restarting = true;
                self.settings.notice = None;
            }
            Err(error) => self.settings.notice = Some((false, error)),
        }
    }

    pub fn daemon_restarted(&mut self, result: Result<String, String>) {
        self.settings.restarting = false;
        self.settings.notice = Some(match result {
            Ok(outcome) => (true, format!("forge-daemon stop: {outcome}. Reconnecting…")),
            Err(error) => (false, format!("Restart failed: {error}")),
        });
    }

    pub fn confirm_factory_reset(&mut self) {
        self.settings.confirm_reset = false;
        if let Some(connection) = &self.connection {
            let _ = connection.factory_reset();
        }
    }
}

pub fn reset_dialog(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    if !s.settings.confirm_reset {
        return;
    }
    let (projects, live, worktrees) = s.store.as_ref().map_or((0, 0, 0), |store| {
        (
            store.projects.len(),
            store
                .sessions
                .iter()
                .filter(|session| session.state.is_active())
                .count(),
            store
                .workspaces
                .iter()
                .filter(|workspace| workspace.managed_by_app)
                .count(),
        )
    });
    let cancel = Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut AppState| s.settings.confirm_reset = false)
        .build(k)
        .key("reset-cancel");
    let reset = Button::new("Reset Forge Node")
        .variant(ButtonVariant::Danger)
        .on_press(AppState::confirm_factory_reset)
        .build(k)
        .key("reset-confirm");
    crate::modal::Modal::new("factory-reset", "Reset Forge Node to factory defaults?")
        .description(reset_description(projects, live, worktrees))
        .width(crate::modal::WIDTH_STANDARD)
        .on_close(|s: &mut AppState| s.settings.confirm_reset = false)
        .child(
            row()
                .gap(crate::ds::SPACE_4)
                .child(el().grow(1.0))
                .child(cancel)
                .child(reset),
        )
        .build(s, k, layer);
}

pub fn restart_dialog(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    if !s.settings.confirm_restart {
        return;
    }
    let cancel = Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut AppState| s.settings.confirm_restart = false)
        .build(k)
        .key("restart-cancel");
    let restart = Button::new("Restart the daemon")
        .variant(ButtonVariant::Danger)
        .on_press(AppState::confirm_restart_daemon)
        .build(k)
        .key("restart-confirm");
    crate::modal::Modal::new("daemon-restart", "Restart the daemon?")
        .description(
            "Every running session ends. Forge Node asks the daemon to stop, kills it if it is \
             still running 10 seconds later, then starts a fresh one and reconnects.",
        )
        .width(crate::modal::WIDTH_STANDARD)
        .on_close(|s: &mut AppState| s.settings.confirm_restart = false)
        .child(
            row()
                .gap(crate::ds::SPACE_4)
                .child(el().grow(1.0))
                .child(cancel)
                .child(restart),
        )
        .build(s, k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reset_confirmation_counts_what_goes() {
        assert_eq!(
            reset_description(1, 0, 2),
            "1 project, 0 live sessions, and 2 worktrees managed by Forge Node will be \
             removed. Dirty managed worktrees are deleted. Forge Node then reconnects as a \
             fresh install."
        );
    }
}
