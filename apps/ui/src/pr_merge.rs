//! Merging a pull request from its detail view. The message is drafted from
//! the pull request as the host reports it, then edited before it goes.

use domain::{CoAuthors, MergeContext, MergeMethod, PullRequest};
use rune::{El, TextEdit, col, text};
use rune_kit::{Button, ButtonVariant, Kit, SegmentedControl, TextArea, TextInput};

use crate::app::AppState;
use crate::pr_url::PullRequestLink;

pub const MERGE_METHOD_KEY: &str = "ui.pr.merge_method";
pub const CO_AUTHORS_KEY: &str = "ui.pr.co_authors";
pub const DELETE_BRANCH_KEY: &str = "ui.pr.delete_branch";

pub const METHODS: [(MergeMethod, &str, &str); 3] = [
    (MergeMethod::Squash, "squash", "Squash"),
    (MergeMethod::Merge, "merge", "Merge commit"),
    (MergeMethod::Rebase, "rebase", "Rebase"),
];

pub const CO_AUTHOR_CHOICES: [(CoAuthors, &str, &str); 3] = [
    (CoAuthors::One, "one", "One"),
    (CoAuthors::All, "all", "All"),
    (CoAuthors::None, "none", "None"),
];

pub const MERGE_DROPPED: &str = "The connection dropped before GitHub answered; check the pull request on the host before merging again.";

/// Anything unknown is the default: `app_state` is untyped text.
#[must_use]
pub fn method(value: Option<&str>) -> MergeMethod {
    METHODS
        .iter()
        .find(|(_, stored, _)| Some(*stored) == value)
        .map_or(MergeMethod::Squash, |(method, ..)| *method)
}

#[must_use]
pub fn co_authors(value: Option<&str>) -> CoAuthors {
    CO_AUTHOR_CHOICES
        .iter()
        .find(|(_, stored, _)| Some(*stored) == value)
        .map_or(CoAuthors::One, |(choice, ..)| *choice)
}

#[must_use]
pub fn delete_branch(value: Option<&str>) -> bool {
    value != Some("false")
}

pub struct MergeDialog {
    pub link: PullRequestLink,
    pub title: String,
    pub base: String,
    pub method: MergeMethod,
    pub subject: TextEdit,
    pub body: TextEdit,
    pub head_oid: Option<String>,
    pub reading: bool,
    pub merging: bool,
    pub error: Option<String>,
}

impl MergeDialog {
    #[must_use]
    pub fn can_merge(&self) -> bool {
        !self.reading
            && !self.merging
            && self.head_oid.is_some()
            && (!self.method.takes_message() || !self.subject.text.trim().is_empty())
    }
}

fn link_of(pr: &PullRequest) -> PullRequestLink {
    PullRequestLink {
        host: pr.host.clone(),
        repository: pr.repository.clone(),
        number: pr.number,
    }
}

impl AppState {
    pub fn open_merge(&mut self, pr: &PullRequest) {
        let link = link_of(pr);
        let mut dialog = MergeDialog {
            link: link.clone(),
            title: pr.title.clone(),
            base: pr.base_ref.clone(),
            method: method(self.pref(MERGE_METHOD_KEY)),
            subject: TextEdit::new(""),
            body: TextEdit::new(""),
            head_oid: None,
            reading: true,
            merging: false,
            error: None,
        };
        match &self.connection {
            Some(connection) => {
                if let Err(error) = connection.merge_context(link) {
                    dialog.reading = false;
                    dialog.error = Some(error);
                }
            }
            None => {
                dialog.reading = false;
                dialog.error = Some("Not connected to the daemon.".into());
            }
        }
        self.pr_merge = Some(dialog);
    }

    /// `PullRequestMergeContextRead`; another dialog's answer is ignored.
    pub fn merge_context_read(
        &mut self,
        host: &str,
        repository: &str,
        number: u32,
        context: Option<&MergeContext>,
        error: Option<String>,
    ) {
        let co_authors = co_authors(self.pref(CO_AUTHORS_KEY));
        let Some(dialog) = self.pr_merge.as_mut() else {
            return;
        };
        if !dialog.reading || !dialog.link.is(host, repository, number) {
            return;
        }
        dialog.reading = false;
        match (context, error) {
            (Some(context), None) => {
                let message = domain::compose_merge_message(number, context, co_authors);
                dialog.subject = TextEdit::new(&message.subject);
                dialog.body = TextEdit::new(&message.body);
                dialog.head_oid = Some(context.head_oid.clone());
            }
            (_, error) => {
                dialog.error =
                    Some(error.unwrap_or_else(|| "GitHub sent nothing to draft from.".into()));
            }
        }
    }

    pub fn submit_merge(&mut self) {
        let delete_branch = delete_branch(self.pref(DELETE_BRANCH_KEY));
        let Some(dialog) = self.pr_merge.as_mut() else {
            return;
        };
        if !dialog.can_merge() {
            return;
        }
        let Some(head_oid) = dialog.head_oid.clone() else {
            return;
        };
        let ask = crate::connection::MergeAsk {
            link: dialog.link.clone(),
            method: dialog.method,
            subject: dialog.subject.text.trim().to_owned(),
            body: dialog.body.text.trim_end().to_owned(),
            head_oid,
            delete_branch,
        };
        let Some(connection) = &self.connection else {
            dialog.error = Some("Not connected to the daemon.".into());
            return;
        };
        match connection.merge_pull_request(ask) {
            Ok(()) => {
                dialog.merging = true;
                dialog.error = None;
            }
            Err(error) => dialog.error = Some(error),
        }
    }

    /// `PullRequestMerged`. A merged pull request's absence from the listing arrived just before it.
    pub fn pull_request_merged(
        &mut self,
        host: &str,
        repository: &str,
        number: u32,
        error: Option<String>,
        queued: Option<String>,
    ) {
        let Some(dialog) = self.pr_merge.as_mut() else {
            return;
        };
        if !dialog.merging || !dialog.link.is(host, repository, number) {
            return;
        }
        if let Some(error) = error {
            dialog.merging = false;
            dialog.error = Some(error);
            return;
        }
        self.pr_merge = None;
        if let Some(queued) = queued {
            // Accepted but not merged: the pull request stays listed, so its detail stays open.
            self.toasts.neutral(
                format!("{repository}#{number} is not merged yet"),
                Some(queued),
            );
            return;
        }
        let shown = self.workbench.pr_detail_held.as_ref().is_some_and(|pr| {
            pr.number == number && pr.repository.eq_ignore_ascii_case(repository)
        });
        if shown && self.workbench.mode == crate::workbench::CenterMode::PrDetail {
            self.close_center();
        }
        self.toasts
            .success(format!("Merged {repository}#{number}"), None);
    }

    /// Escape and the scrim too: a merge already sent stays on screen until its answer.
    pub fn close_merge(&mut self) {
        if !self.pr_merge.as_ref().is_some_and(|dialog| dialog.merging) {
            self.pr_merge = None;
        }
    }

    /// The daemon refused before starting: a read or merge it will never answer.
    pub fn merge_refused(&mut self, message: &str) {
        if let Some(dialog) = self.pr_merge.as_mut()
            && (dialog.reading || dialog.merging)
        {
            dialog.reading = false;
            dialog.merging = false;
            dialog.error = Some(message.to_owned());
        }
    }

    pub fn merge_reconnected(&mut self) {
        if let Some(dialog) = self.pr_merge.as_mut()
            && (dialog.reading || dialog.merging)
        {
            dialog.reading = false;
            dialog.merging = false;
            dialog.error = Some(MERGE_DROPPED.to_owned());
        }
    }
}

pub fn dialog(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(dialog) = &s.pr_merge else {
        return;
    };
    let labels: Vec<&str> = METHODS.iter().map(|(_, _, label)| *label).collect();
    let chosen = METHODS
        .iter()
        .position(|(method, ..)| *method == dialog.method);
    let methods = SegmentedControl::new(&labels, chosen)
        .label("Merge method")
        .fit()
        .on_pick(|s: &mut AppState, index: usize, _tx| {
            if let (Some(dialog), Some((method, ..))) = (s.pr_merge.as_mut(), METHODS.get(index)) {
                dialog.method = *method;
            }
        })
        .build(k)
        .key("pr-merge-method");
    let note = match (&dialog.error, dialog.reading, dialog.merging) {
        (Some(error), ..) => error.clone(),
        (None, true, _) => "Reading the pull request's commits…".into(),
        (None, _, true) => "Merging on the host…".into(),
        (None, false, false) if dialog.method.takes_message() => format!(
            "One commit on {} with this message. GitHub refuses the merge if anything was \
             pushed since this was read.",
            dialog.base
        ),
        (None, false, false) => {
            format!("Each commit lands on {} with its own message.", dialog.base)
        }
    };
    let mut body = col().w_full().gap(crate::ds::SPACE_6).child(
        text(format!(
            "{}#{} · {}",
            dialog.link.repository, dialog.link.number, dialog.title
        ))
        .key("pr-merge-title")
        .font(k.ty.small)
        .color(k.c.text_muted)
        .truncate()
        .min_w(0.0),
    );
    body = body.child(methods);
    if dialog.method.takes_message() {
        body = body
            .child(
                TextInput::new(&dialog.subject)
                    .label("Subject")
                    .width(None)
                    .on_edit(|s: &mut AppState| match s.pr_merge.as_mut() {
                        Some(dialog) => &mut dialog.subject,
                        None => &mut s.scratch_edit,
                    })
                    .build(k)
                    .key("pr-merge-subject"),
            )
            .child(
                TextArea::new(&dialog.body)
                    .label("Message")
                    .on_edit(|s: &mut AppState| match s.pr_merge.as_mut() {
                        Some(dialog) => &mut dialog.body,
                        None => &mut s.scratch_edit,
                    })
                    .build(k)
                    .key("pr-merge-body")
                    .h(160.0),
            );
    }
    body = body.child(
        text(note)
            .key("pr-merge-note")
            .role("status")
            .font(k.ty.text_xsmall)
            .color(if dialog.error.is_some() {
                k.c.warning.fg
            } else {
                k.c.text_faint
            })
            .wrap()
            .pb(crate::ds::SPACE_4),
    );
    crate::modal::Modal::new("pr-merge", "Merge pull request")
        .width(crate::modal::WIDTH_STANDARD)
        .on_close(|s: &mut AppState| s.close_merge())
        .child(body)
        .footer([
            Button::new("Cancel")
                .variant(ButtonVariant::GhostMuted)
                .disabled(dialog.merging)
                .help(if dialog.merging {
                    "A merge on the host cannot be called back; wait for its answer"
                } else {
                    "Close without merging"
                })
                .on_press(|s: &mut AppState| s.close_merge())
                .build(k)
                .key("pr-merge-cancel"),
            Button::new(if dialog.merging {
                "Merging…"
            } else {
                "Merge"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(!dialog.can_merge())
            .on_press(|s: &mut AppState| s.submit_merge())
            .build(k)
            .key("pr-merge-go"),
        ])
        .build(s, k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_choices_read_back_and_anything_else_is_the_default() {
        for (choice, stored, _) in METHODS {
            assert_eq!(method(Some(stored)), choice);
        }
        assert_eq!(method(Some("octopus")), MergeMethod::Squash);
        assert_eq!(method(None), MergeMethod::Squash);
        assert_eq!(co_authors(Some("all")), CoAuthors::All);
        assert_eq!(co_authors(None), CoAuthors::One);
        assert!(delete_branch(None));
        assert!(!delete_branch(Some("false")));
    }
}
