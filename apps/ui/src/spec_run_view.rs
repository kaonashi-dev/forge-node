//! One spec run as a centre page: its stage, what the gate shows, and the decision.
//!
//! The content is read through the daemon (`GetSpecRun`) when the panel
//! opens and again when the run's `updated_at` moves, never per frame.

use domain::spec_run::draft::Rating;
use domain::spec_run::model::{
    Delivery, DocKind, GateDecision, Placement, Route, SpecOptions, SpecRunDetail, SpecRunView,
    SpecStage,
};
use domain::{ReviewId, SpecRunId, Timestamp};
use rune::{El, ScrollSpec, TextEdit, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, Checkbox, ControlSize, Kit, Markdown, SegmentedControl, Switch,
    TextArea, TextInput,
};

use crate::app::AppState;
use crate::ds::{self, Tone};
use crate::spec_gate::{self, Choices, CriterionRow, Next};
use crate::theme::Roles;
use crate::workbench::CenterMode;

const ID_W: f32 = 64.0;
const FACT_W: f32 = 72.0;
const RAIL_W: f32 = 360.0;
const READING_MAX_W: f32 = 880.0;
const REASON_ROWS: (usize, usize) = (2, 8);
const STATE_W: f32 = 96.0;
const DELIVERIES: [(Delivery, &str); 3] = [
    (Delivery::NoCommit, "No commit"),
    (Delivery::Commit, "Commit on its branch"),
    (Delivery::DraftPr, "Draft PR after G3"),
];

pub struct SpecPanel {
    pub run: SpecRunId,
    pub detail: Option<Box<SpecRunDetail>>,
    pub criteria: Vec<CriterionRow>,
    pub draft: spec_gate::DraftSummary,
    /// The `updated_at` the last read was asked for.
    pub asked: Option<Timestamp>,
    pub load_error: Option<String>,
    /// The stage the editable copy below was seeded for; a reload inside the
    /// same stage keeps what the person has typed.
    pub seeded: Option<SpecStage>,
    pub options: Option<SpecOptions>,
    pub worktree: bool,
    pub branch: TextEdit,
    pub save_gate_action: bool,
    pub manual_checked: Vec<String>,
    pub next: Next,
    pub reason: TextEdit,
    pub sending: bool,
    pub error: Option<String>,
    pub review_asked: Option<ReviewId>,
    /// The run's Forge Review as another round's text, and how many findings it left out.
    pub review_round: Option<(String, usize)>,
}

impl SpecPanel {
    #[must_use]
    pub fn new(run: SpecRunId) -> Self {
        Self {
            run,
            detail: None,
            criteria: Vec::new(),
            draft: spec_gate::DraftSummary::default(),
            asked: None,
            load_error: None,
            seeded: None,
            options: None,
            worktree: true,
            branch: TextEdit::new(""),
            save_gate_action: false,
            manual_checked: Vec::new(),
            next: Next::Finish,
            reason: TextEdit::new(""),
            sending: false,
            error: None,
            review_asked: None,
            review_round: None,
        }
    }

    fn seed(&mut self, run: &SpecRunView) {
        self.seeded = Some(run.stage);
        self.options = Some(run.options.clone());
        self.worktree = matches!(run.options.placement, Placement::Worktree { .. });
        self.branch = TextEdit::new(worktree_branch(&run.options).unwrap_or_default());
        self.save_gate_action = false;
        self.manual_checked.clone_from(&run.manual_checked);
        self.next = Next::Finish;
        self.reason = TextEdit::new("");
        self.error = None;
    }

    fn use_review_round(&mut self) {
        if let Some((text, _)) = &self.review_round {
            self.reason = TextEdit::new(text.clone());
            self.next = Next::AnotherRound;
        }
    }

    /// What the person typed, with the placement taken from the branch field.
    fn edited_options(&self, run: &SpecRunView) -> Option<SpecOptions> {
        let mut options = self.options.clone()?;
        let fallback = worktree_branch(&run.options)
            .map_or_else(|| crate::spec_run::default_branch(&run.name), str::to_owned);
        options.placement = spec_gate::placement(self.worktree, &self.branch.text, &fallback);
        Some(options)
    }
}

fn worktree_branch(options: &SpecOptions) -> Option<&str> {
    match &options.placement {
        Placement::Worktree { branch, .. } => Some(branch.as_str()),
        Placement::Checkout => None,
    }
}

fn live_run(s: &AppState, id: SpecRunId) -> Option<&SpecRunView> {
    s.store
        .as_ref()
        .and_then(|store| store.spec_runs.iter().find(|run| run.id == id))
        .or_else(|| {
            s.spec_panel
                .as_ref()
                .and_then(|panel| panel.detail.as_deref())
                .map(|detail| &detail.run)
                .filter(|run| run.id == id)
        })
}

impl AppState {
    /// Shows the run in the centre. Coming back to the run already open keeps
    /// what was typed, so a look at the terminal does not cost the reason.
    pub fn open_spec_run(&mut self, id: SpecRunId) {
        if self.spec_panel.as_ref().is_none_or(|panel| panel.run != id) {
            self.spec_panel = Some(SpecPanel::new(id));
            self.load_spec_run();
        }
        self.show_mode(CenterMode::SpecRun);
    }

    fn leave_spec_run(&mut self) {
        self.spec_panel = None;
        if self.workbench.mode == CenterMode::SpecRun {
            self.workbench.show(CenterMode::Session);
        }
    }

    /// Run Spec with the approved draft pasted in: the GUI never reads the run's directory
    /// (ADR-012), and the spec fits the inline cap it was saved under.
    fn run_drafted_spec(&mut self) {
        let Some((workspace, spec)) = self.spec_panel.as_ref().and_then(|panel| {
            let detail = panel.detail.as_ref()?;
            Some((detail.run.workspace_id, detail.spec.clone()?))
        }) else {
            return;
        };
        self.leave_spec_run();
        self.spec_dialog = Some(crate::spec_run::SpecDialog::new(
            crate::spec_run::SpecMode::Run,
            workspace,
            &spec,
            self.store.as_ref(),
        ));
    }

    fn load_spec_run(&mut self) {
        let Some(id) = self.spec_panel.as_ref().map(|panel| panel.run) else {
            return;
        };
        let updated = live_run(self, id).map(|run| run.updated_at);
        let result = match &self.connection {
            Some(connection) => connection.get_spec_run(self.generation, id),
            None => Err("Not connected to the daemon.".to_string()),
        };
        if let Some(panel) = self.spec_panel.as_mut() {
            panel.asked = updated.or(panel.asked);
            panel.load_error = result.err();
        }
    }

    /// The open panel's reads asked on the old connection are never answered.
    pub fn spec_panel_reconnected(&mut self) {
        let Some(panel) = self.spec_panel.as_mut() else {
            return;
        };
        if panel.review_round.is_none() {
            panel.review_asked = None;
        }
        self.load_spec_run();
    }

    /// A `SpecRunUpdated` for the open run re-reads it once per update.
    pub fn spec_run_changed(&mut self, run: &SpecRunView) {
        let stale = self.spec_panel.as_ref().is_some_and(|panel| {
            panel.run == run.id && spec_gate::needs_reload(panel.asked, run.updated_at)
        });
        if stale {
            self.load_spec_run();
        }
    }

    pub fn apply_spec_run(
        &mut self,
        id: SpecRunId,
        result: Result<Box<SpecRunDetail>, String>,
    ) -> bool {
        let Some(panel) = self.spec_panel.as_mut().filter(|panel| panel.run == id) else {
            return false;
        };
        match result {
            Ok(detail) => {
                if panel.seeded != Some(detail.run.stage) {
                    panel.seed(&detail.run);
                }
                panel.criteria = detail
                    .report
                    .as_deref()
                    .map(spec_gate::criteria_rows)
                    .unwrap_or_default();
                panel.draft = spec_gate::draft_summary(&detail.run, detail.spec.as_deref());
                panel.detail = Some(detail);
                panel.load_error = None;
            }
            Err(error) => panel.load_error = Some(error),
        }
        self.read_spec_review(None);
        true
    }

    fn send_spec_gate(&mut self, decision: Option<GateDecision>) {
        let Some(id) = self.spec_panel.as_ref().map(|panel| panel.run) else {
            return;
        };
        let reject = matches!(decision, Some(GateDecision::Reject { .. }));
        let gate = live_run(self, id).and_then(|run| {
            if reject {
                spec_gate::reject_gate(run.stage)
            } else {
                spec_gate::gate(run.stage)
            }
        });
        let (Some(gate), Some(decision)) = (gate, decision) else {
            return;
        };
        let result = match &self.connection {
            Some(connection) => connection.spec_gate(id, gate, decision),
            None => Err("Not connected to the daemon.".to_string()),
        };
        if let Some(panel) = self.spec_panel.as_mut() {
            panel.sending = result.is_ok();
            panel.error = result.err();
        }
    }

    fn approve_spec_gate(&mut self) {
        let decision = self.spec_panel.as_ref().and_then(|panel| {
            let run = live_run(self, panel.run)?;
            approval(panel, run)
        });
        self.send_spec_gate(decision);
    }

    fn refuse_spec_gate(&mut self, reject: bool) {
        let decision = self
            .spec_panel
            .as_ref()
            .and_then(|panel| spec_gate::refuse(reject, &panel.reason.text));
        self.send_spec_gate(decision);
    }

    /// The daemon's answer to a gate decision: the run moves on and the panel
    /// closes, or the panel says why it did not.
    pub fn spec_gate_result(&mut self, ok: bool, message: &str) {
        if ok {
            self.leave_spec_run();
        } else if let Some(panel) = self.spec_panel.as_mut() {
            panel.sending = false;
            panel.error = Some(message.to_owned());
        }
    }

    /// G3 reads the run's Forge Review once per open panel, and again when that review completes.
    pub fn read_spec_review(&mut self, updated: Option<&domain::ReviewRun>) {
        let Some(panel) = self.spec_panel.as_ref() else {
            return;
        };
        let Some(run) = live_run(self, panel.run) else {
            return;
        };
        let (Some(review), SpecStage::ResultGate) = (run.review_id, run.stage) else {
            return;
        };
        let ask = match updated {
            Some(updated) => {
                updated.id == review && updated.status == domain::ReviewStatus::Completed
            }
            None => panel.review_asked != Some(review),
        };
        if !ask {
            return;
        }
        let workspace = run.coder_workspace_id.unwrap_or(run.workspace_id);
        let sent = self.connection.as_ref().is_some_and(|connection| {
            connection
                .get_review(self.generation, workspace, review)
                .is_ok()
        });
        if let Some(panel) = self.spec_panel.as_mut().filter(|_| sent) {
            panel.review_asked = Some(review);
        }
    }

    /// Whether `run` is the open G3's Forge Review; its standing findings become the offer.
    pub fn spec_review_read(
        &mut self,
        run: &domain::ReviewRun,
        findings: &[domain::Finding],
    ) -> bool {
        let wanted = self
            .spec_panel
            .as_ref()
            .and_then(|panel| live_run(self, panel.run))
            .and_then(|spec| spec.review_id);
        if wanted != Some(run.id) {
            return false;
        }
        if let Some(panel) = self.spec_panel.as_mut() {
            panel.review_round = domain::spec_run::stages::review_round_text(run.status, findings);
        }
        true
    }
}

fn approval(panel: &SpecPanel, run: &SpecRunView) -> Option<GateDecision> {
    let options = panel.edited_options(run);
    spec_gate::approve(
        run.stage,
        run.route,
        &Choices {
            options: options.as_ref(),
            save_gate_action: panel.save_gate_action,
            manual_checked: &panel.manual_checked,
            next: (run.stage == SpecStage::ResultGate).then_some(panel.next),
            reason: &panel.reason.text,
        },
    )
}

fn route_label(route: Route) -> &'static str {
    match route {
        Route::Short => "short: the spec carries the plan",
        Route::Standard => "standard",
        Route::Full => "full: one task per capability",
    }
}

fn with_panel(s: &mut AppState, f: impl FnOnce(&mut SpecPanel)) {
    if let Some(panel) = s.spec_panel.as_mut() {
        f(panel);
    }
}

fn heading(k: &Kit, words: impl Into<String>) -> El {
    text(words.into())
        .font(k.ty.small_medium)
        .color(k.c.text_base)
}

fn faint(k: &Kit, words: impl Into<String>) -> El {
    text(words.into())
        .font(k.ty.text_xsmall)
        .color(k.c.text_faint)
        .wrap()
}

/// `read` is the run as the document was read with: its `updated_at` moves only
/// when a new read lands, so the parse runs once per read rather than per frame.
fn document(k: &Kit, key: &str, body: Option<&str>, missing: &str, read: &SpecRunView) -> El {
    let Some(body) = body.filter(|body| !body.trim().is_empty()) else {
        return faint(k, missing.to_owned()).key(key.to_owned());
    };
    let version = (
        read.id,
        read.updated_at.0,
        crate::workbench::view::kit_fingerprint(k),
    );
    rune::memo(key.to_owned(), version, || {
        col()
            .w_full()
            .child(Markdown::new(body.to_owned()).build(k))
    })
}

fn link(k: &Kit, key: &str, label: &'static str, url: Option<&String>) -> Option<El> {
    let url = url?.clone();
    Some(
        Button::new(label)
            .icon(&crate::glyphs::GLOBE)
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help(url.clone())
            .on_press_tx(move |_s: &mut AppState, tx| {
                let _ = tx.open_url(&url);
            })
            .build(k)
            .key(key.to_owned()),
    )
}

fn cells(k: &Kit, key: String, columns: [(String, Option<f32>, bool); 4], ink: rune::Color) -> El {
    let mut line = row()
        .key(key)
        .w_full()
        .gap(crate::ds::SPACE_4)
        .items_start();
    for (words, width, mono) in columns {
        let cell = text(words)
            .font(if mono { k.ty.mono } else { k.ty.small })
            .color(ink)
            .wrap();
        line = line.child(match width {
            Some(width) => cell.w(width),
            None => cell.grow(1.0).min_w(0.0),
        });
    }
    line
}

fn planned_checks(k: &Kit, checks: &[(String, String)], shared: &[String]) -> El {
    let mut table = col()
        .key("spec-planned-checks")
        .role("table")
        .label("The commands Forge will run")
        .w_full()
        .gap(crate::ds::SPACE_2);
    if checks.is_empty() {
        return table.child(faint(k, "The plan names no command."));
    }
    for (index, (criterion, command)) in checks.iter().enumerate() {
        table = table.child(
            row()
                .key(format!("spec-check-{index}"))
                .w_full()
                .gap(crate::ds::SPACE_4)
                .items_start()
                .child(
                    text(criterion.clone())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .w(ID_W),
                )
                .child(
                    text(command.clone())
                        .font(k.ty.mono)
                        .color(k.c.text_base)
                        .wrap()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    for (index, warning) in shared.iter().enumerate() {
        table = table.child(
            text(warning.clone())
                .font(k.ty.small)
                .color(k.c.warning.fg)
                .wrap()
                .key(format!("spec-shared-check-{index}")),
        );
    }
    table
}

fn criteria_table(k: &Kit, rows: &[CriterionRow]) -> El {
    let mut table = col()
        .key("spec-criteria")
        .role("table")
        .label("Acceptance criteria")
        .w_full()
        .gap(crate::ds::SPACE_2);
    if rows.is_empty() {
        return table.child(faint(k, "The report has no criteria block."));
    }
    let header = |words: &str| (words.to_owned(), None, false);
    table = table.child(cells(
        k,
        "spec-criteria-head".into(),
        [
            ("ID".into(), Some(ID_W), false),
            ("State".into(), Some(STATE_W), false),
            header("How it was proven"),
            header("Result"),
        ],
        k.c.text_muted,
    ));
    for criterion in rows {
        table = table.child(cells(
            k,
            format!("spec-criterion-{}", criterion.id),
            [
                (criterion.id.clone(), Some(ID_W), false),
                (criterion.state.to_owned(), Some(STATE_W), false),
                (criterion.proof.clone(), None, true),
                (criterion.result.clone(), None, false),
            ],
            k.c.text_base,
        ));
    }
    table
}

fn options_editor(k: &Kit, panel: &SpecPanel, stage: SpecStage) -> Option<El> {
    let options = panel.options.as_ref()?;
    let mut editor = col()
        .key("spec-options")
        .w_full()
        .gap(crate::ds::SPACE_4)
        .child(
            SegmentedControl::new(
                &["New worktree", "This checkout"],
                Some(usize::from(!panel.worktree)),
            )
            .label("Where the coder works")
            .fit()
            .on_pick(|s: &mut AppState, index: usize, _| {
                with_panel(s, |panel| panel.worktree = index == 0);
            })
            .build(k)
            .key("spec-options-placement"),
        );
    if panel.worktree {
        editor = editor.child(
            TextInput::new(&panel.branch)
                .label("Worktree branch")
                .placeholder("Empty: spec/<the run's name>")
                .width(None)
                .on_edit(|s: &mut AppState| match s.spec_panel.as_mut() {
                    Some(panel) => &mut panel.branch,
                    None => &mut s.scratch_edit,
                })
                .build(k)
                .key("spec-options-branch"),
        );
    }
    let delivery_labels: Vec<&str> = DELIVERIES.iter().map(|(_, label)| *label).collect();
    let rounds_labels = crate::spec_run::ROUNDS.map(|count| count.to_string());
    let (forge_review, per_stage, offline, save) = (
        options.forge_review,
        options.session_per_stage,
        options.checks_offline,
        panel.save_gate_action,
    );
    editor = editor
        .child(
            SegmentedControl::new(
                &delivery_labels,
                DELIVERIES.iter().position(|(d, _)| *d == options.delivery),
            )
            .label("Delivery")
            .fit()
            .on_pick(|s: &mut AppState, index: usize, _| {
                with_panel(s, |panel| {
                    if let (Some(options), Some((delivery, _))) =
                        (panel.options.as_mut(), DELIVERIES.get(index))
                    {
                        options.delivery = *delivery;
                    }
                });
            })
            .build(k)
            .key("spec-options-delivery"),
        )
        .child(
            SegmentedControl::new(
                &rounds_labels,
                crate::spec_run::ROUNDS
                    .iter()
                    .position(|count| *count == options.rounds),
            )
            .label("Review rounds")
            .fit()
            .on_pick(|s: &mut AppState, index: usize, _| {
                with_panel(s, |panel| {
                    if let (Some(options), Some(count)) =
                        (panel.options.as_mut(), crate::spec_run::ROUNDS.get(index))
                    {
                        options.rounds = *count;
                    }
                });
            })
            .build(k)
            .key("spec-options-rounds"),
        )
        .child(
            Switch::new(forge_review)
                .label("Forge Review")
                .on_toggle(move |s: &mut AppState| {
                    with_panel(s, |panel| {
                        if let Some(options) = panel.options.as_mut() {
                            options.forge_review = !forge_review;
                        }
                    });
                })
                .build(k)
                .key("spec-options-review"),
        )
        .child(
            Switch::new(per_stage)
                .label("New session per stage")
                .on_toggle(move |s: &mut AppState| {
                    with_panel(s, |panel| {
                        if let Some(options) = panel.options.as_mut() {
                            options.session_per_stage = !per_stage;
                        }
                    });
                })
                .build(k)
                .key("spec-options-per-stage"),
        )
        .child(
            Switch::new(offline)
                .label("Run checks without network")
                .on_toggle(move |s: &mut AppState| {
                    with_panel(s, |panel| {
                        if let Some(options) = panel.options.as_mut() {
                            options.checks_offline = !offline;
                        }
                    });
                })
                .build(k)
                .key("spec-options-offline"),
        );
    if stage == SpecStage::PlanGate || stage == SpecStage::SpecGate {
        editor = editor.child(
            Checkbox::new(save)
                .label("Save the gate as the project's gate action")
                .on_toggle(move |s: &mut AppState| {
                    with_panel(s, |panel| panel.save_gate_action = !save);
                })
                .build(k)
                .key("spec-options-save-gate"),
        );
    }
    Some(editor)
}

fn rail_section(k: &Kit, key: &str, title: &str, count: Option<usize>, body: El) -> El {
    col()
        .key(key.to_owned())
        .w_full()
        .gap(ds::SPACE_2)
        .child(ds::section_header(k, title, count, None))
        .child(col().w_full().pl(ds::SPACE_2).child(body))
}

fn fact(k: &Kit, key: &str, label: &str, value: String) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .gap(ds::SPACE_4)
        .items_start()
        .child(
            text(label.to_owned())
                .font(k.ty.small)
                .color(k.c.text_faint)
                .w(FACT_W),
        )
        .child(
            text(value)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
}

fn status_line(k: &Kit, roles: &Roles, key: String, tone: Tone, label: String) -> El {
    row()
        .key(key)
        .w_full()
        .gap(ds::SPACE_4)
        .items_center()
        .child(ds::dot(k, roles, tone))
        .child(
            text(label)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        )
}

fn overview(k: &Kit, run: &SpecRunView, summary: &spec_gate::DraftSummary) -> Option<El> {
    let mut facts = col().w_full().gap(ds::SPACE_3);
    let mut any = false;
    if run.draft.is_none() {
        facts = facts.child(fact(
            k,
            "spec-route",
            "Route",
            route_label(run.route).to_owned(),
        ));
        any = true;
    }
    for (key, label, value) in [
        ("spec-kind", "Kind", &summary.kind),
        ("spec-decision", "Decision", &summary.decision),
        ("spec-criteria-diff", "Last save", &summary.changes),
    ] {
        if let Some(value) = value {
            facts = facts.child(fact(k, key, label, value.clone()));
            any = true;
        }
    }
    any.then(|| rail_section(k, "spec-overview", "Overview", None, facts))
}

fn readiness(k: &Kit, roles: &Roles, rows: &[(&'static str, &'static str)]) -> El {
    let (open, clear) = spec_gate::open_readiness(rows);
    let mut list = col().w_full().gap(ds::SPACE_3);
    if open.is_empty() {
        return list.child(status_line(
            k,
            roles,
            "spec-readiness-clear".into(),
            Tone::Success,
            format!("All {clear} areas clear"),
        ));
    }
    for (name, rating) in open {
        let tone = if rating == Rating::Missing.as_str() {
            Tone::Danger
        } else {
            Tone::Warning
        };
        list = list.child(status_line(
            k,
            roles,
            format!("spec-readiness-{name}"),
            tone,
            format!("{name}: {}", rating.to_lowercase()),
        ));
    }
    if clear > 0 {
        list = list.child(faint(k, format!("{clear} other areas clear")));
    }
    list
}

fn risks(k: &Kit, roles: &Roles, rows: &[spec_gate::RiskRow]) -> El {
    let indent = ds::DOT + ds::SPACE_4;
    let mut list = col().w_full().gap(ds::SPACE_5);
    for (index, risk) in rows.iter().enumerate() {
        let tone = if risk.weighed {
            Tone::Success
        } else {
            Tone::Warning
        };
        let mut item = col()
            .key(format!("spec-risk-{index}"))
            .w_full()
            .gap(ds::SPACE_1)
            .child(
                row()
                    .w_full()
                    .gap(ds::SPACE_4)
                    .items_center()
                    .child(ds::dot(k, roles, tone))
                    .child(
                        text(risk.name.clone())
                            .font(k.ty.small_medium)
                            .color(k.c.text_base)
                            .wrap()
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            )
            .child(
                text(risk.handled.clone())
                    .font(k.ty.small)
                    .color(if risk.weighed {
                        k.c.text_muted
                    } else {
                        k.c.warning.fg
                    })
                    .wrap()
                    .pl(indent),
            );
        if let Some(reason) = &risk.suggested {
            item = item.child(
                text(format!("Suggested by Forge · {reason}"))
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .wrap()
                    .pl(indent),
            );
        }
        list = list.child(item);
    }
    list
}

fn draft_rail(k: &Kit, roles: &Roles, run: &SpecRunView, summary: &spec_gate::DraftSummary) -> El {
    let mut rail = col().key("spec-draft-summary").w_full().gap(ds::SPACE_7);
    if !summary.warnings.is_empty() {
        let mut list = col().w_full().gap(ds::SPACE_3);
        for (index, warning) in summary.warnings.iter().enumerate() {
            list = list.child(
                text(warning.clone())
                    .font(k.ty.small)
                    .color(k.c.warning.fg)
                    .wrap()
                    .key(format!("spec-warning-{index}")),
            );
        }
        rail = rail.child(rail_section(
            k,
            "spec-warnings",
            "Warnings",
            Some(summary.warnings.len()),
            list,
        ));
    }
    rail = rail.children(overview(k, run, summary));
    if !summary.readiness.is_empty() {
        rail = rail.child(rail_section(
            k,
            "spec-readiness",
            "Readiness",
            None,
            readiness(k, roles, &summary.readiness),
        ));
    }
    if !summary.risks.is_empty() {
        rail = rail.child(rail_section(
            k,
            "spec-risks",
            "Risks",
            Some(summary.risks.len()),
            risks(k, roles, &summary.risks),
        ));
    }
    rail
}

fn result_main(k: &Kit, panel: &SpecPanel, run: &SpecRunView) -> El {
    col()
        .key("spec-result")
        .w_full()
        .gap(ds::SPACE_6)
        .child(heading(
            k,
            format!(
                "Outcome: {}",
                run.outcome.map_or("not reported", spec_gate::outcome_label)
            ),
        ))
        .child(criteria_table(k, &panel.criteria))
}

fn result_rail(k: &Kit, panel: &SpecPanel, run: &SpecRunView, detail: &SpecRunDetail) -> El {
    let mut rail = col().key("spec-result-rail").w_full().gap(ds::SPACE_7);
    if !detail.manual_checks.is_empty() {
        let mut checks = col().key("spec-manual").w_full().gap(ds::SPACE_3);
        for (index, check) in detail.manual_checks.iter().enumerate() {
            let on = panel.manual_checked.contains(check);
            let named = check.clone();
            checks = checks.child(
                Checkbox::new(on)
                    .label(check.clone())
                    .on_toggle(move |s: &mut AppState| {
                        with_panel(s, |panel| {
                            if on {
                                panel.manual_checked.retain(|c| *c != named);
                            } else {
                                panel.manual_checked.push(named.clone());
                            }
                        });
                    })
                    .build(k)
                    .key(format!("spec-manual-{index}")),
            );
        }
        rail = rail.child(rail_section(
            k,
            "spec-manual-section",
            "Manual checks you ran",
            None,
            checks,
        ));
    }
    if let Some((_, left_out)) = &panel.review_round {
        let mut offer = col().w_full().gap(ds::SPACE_3).child(
            Button::new("Send its findings to another round")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut AppState| with_panel(s, SpecPanel::use_review_round))
                .build(k)
                .key("spec-review-round"),
        );
        if *left_out > 0 {
            offer = offer.child(faint(
                k,
                format!("{left_out} findings do not fit in a round's text and are left out."),
            ));
        }
        rail = rail.child(rail_section(k, "spec-review", "Forge Review", None, offer));
    }
    let choices = spec_gate::next_choices(&run.options);
    let labels: Vec<&str> = choices.iter().map(|next| next.label()).collect();
    let picks = choices.clone();
    rail.child(rail_section(
        k,
        "spec-next-section",
        "What next",
        None,
        SegmentedControl::new(&labels, choices.iter().position(|next| *next == panel.next))
            .label("What next")
            .fit()
            .on_pick(move |s: &mut AppState, index: usize, _| {
                if let Some(next) = picks.get(index).copied() {
                    with_panel(s, |panel| panel.next = next);
                }
            })
            .build(k)
            .key("spec-next"),
    ))
}

fn stage_main(k: &Kit, panel: &SpecPanel, run: &SpecRunView, detail: &SpecRunDetail) -> El {
    match run.stage {
        SpecStage::SpecGate => document(
            k,
            "spec-document",
            detail.spec.as_deref(),
            "The spec has not been saved yet.",
            &detail.run,
        ),
        SpecStage::PlanGate => document(
            k,
            "spec-plan",
            detail.plan.as_deref(),
            "The plan has not been saved yet.",
            &detail.run,
        ),
        SpecStage::ResultGate => result_main(k, panel, run),
        _ => {
            let sessions = run.sessions.len();
            col()
                .key("spec-stage")
                .w_full()
                .gap(ds::SPACE_6)
                .child(faint(
                    k,
                    format!("{sessions} session{}", if sessions == 1 { "" } else { "s" }),
                ))
                .children(
                    (run.stage == SpecStage::Exited)
                        .then(|| document(k, "spec-exit", detail.exit.as_deref(), "", &detail.run)),
                )
                .children(
                    (run.draft.is_some() && run.stage == SpecStage::Done).then(|| {
                        document(k, "spec-document", detail.spec.as_deref(), "", &detail.run)
                    }),
                )
        }
    }
}

fn stage_rail(
    k: &Kit,
    roles: &Roles,
    panel: &SpecPanel,
    run: &SpecRunView,
    detail: &SpecRunDetail,
) -> Option<El> {
    let options = |rail: El| match options_editor(k, panel, run.stage) {
        Some(editor) => rail.child(rail_section(
            k,
            "spec-options-section",
            "How the coder works",
            None,
            editor,
        )),
        None => rail,
    };
    match run.stage {
        SpecStage::SpecGate => {
            let rail = draft_rail(k, roles, run, &panel.draft);
            Some(
                if run.draft.is_none() && spec_gate::edits_options(run.stage, run.route) {
                    options(rail)
                } else {
                    rail
                },
            )
        }
        SpecStage::PlanGate => Some(options(
            col()
                .key("spec-plan-rail")
                .w_full()
                .gap(ds::SPACE_7)
                .child(rail_section(
                    k,
                    "spec-planned-section",
                    "Commands Forge will run",
                    Some(detail.planned_checks.len()),
                    planned_checks(k, &detail.planned_checks, &detail.shared_checks),
                )),
        )),
        SpecStage::ResultGate => Some(result_rail(k, panel, run, detail)),
        _ => None,
    }
}

fn head(k: &Kit, roles: &Roles, run: &SpecRunView, at_gate: bool) -> El {
    let tone = if at_gate {
        Tone::NeedsYou
    } else if run.stage.is_closed() {
        Tone::Neutral
    } else {
        Tone::Info
    };
    row()
        .key("spec-head")
        .w_full()
        .px(ds::SPACE_7)
        .py(ds::SPACE_5)
        .gap(ds::SPACE_5)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(ds::SPACE_3)
                .child(
                    text(run.name.clone())
                        .key("spec-title")
                        .role("heading")
                        .font(k.ty.body_medium)
                        .color(k.c.text_strong)
                        .truncate(),
                )
                .child(
                    row()
                        .child(ds::chip(k, roles, spec_gate::progress(run), tone))
                        .key("spec-progress"),
                ),
        )
        .children(link(
            k,
            "spec-artifact-link",
            "Spec artifact",
            run.spec_artifact_url.as_ref(),
        ))
        .children(link(
            k,
            "spec-report-link",
            "Report artifact",
            run.report_artifact_url.as_ref(),
        ))
}

fn reason_field(panel: &SpecPanel, placeholder: &'static str, k: &Kit) -> El {
    TextArea::new(&panel.reason)
        .label("Reason")
        .placeholder(placeholder)
        .width(None)
        .auto_grow(REASON_ROWS.0, REASON_ROWS.1)
        .on_edit(|s: &mut AppState| match s.spec_panel.as_mut() {
            Some(panel) => &mut panel.reason,
            None => &mut s.scratch_edit,
        })
        .build(k)
        .key("spec-reason")
}

/// The reason field and the buttons that send it, pinned under the document.
fn decision(k: &Kit, panel: &SpecPanel, run: &SpecRunView) -> Option<El> {
    let blank = panel.reason.text.trim().is_empty() || panel.sending;
    let (field, buttons) = if spec_gate::gate(run.stage).is_some() && panel.detail.is_some() {
        let another = run.stage == SpecStage::ResultGate && panel.next == Next::AnotherRound;
        let approve_label = if run.stage == SpecStage::ResultGate {
            panel.next.label()
        } else if run.draft.is_some() {
            "Approve and finish"
        } else {
            "Approve"
        };
        (
            reason_field(
                panel,
                if another {
                    "What the coder should do in the next round"
                } else {
                    "Why: what to change, or why to stop (needed to request changes or reject)"
                },
                k,
            ),
            vec![
                Button::new("Reject")
                    .variant(ButtonVariant::Danger)
                    .disabled(blank)
                    .on_press(|s: &mut AppState| s.refuse_spec_gate(true))
                    .build(k)
                    .key("spec-reject"),
                Button::new("Request changes")
                    .variant(ButtonVariant::Neutral)
                    .disabled(blank)
                    .on_press(|s: &mut AppState| s.refuse_spec_gate(false))
                    .build(k)
                    .key("spec-changes"),
                Button::new(if panel.sending {
                    "Sending…"
                } else {
                    approve_label
                })
                .variant(ButtonVariant::Contrast)
                .disabled(panel.sending || approval(panel, run).is_none())
                .on_press(|s: &mut AppState| s.approve_spec_gate())
                .build(k)
                .key("spec-approve"),
            ],
        )
    } else if !run.stage.is_closed() && panel.detail.is_some() {
        (
            reason_field(panel, "Why to stop this run (needed to reject it)", k),
            vec![
                Button::new("Reject run")
                    .variant(ButtonVariant::Danger)
                    .disabled(blank)
                    .on_press(|s: &mut AppState| s.refuse_spec_gate(true))
                    .build(k)
                    .key("spec-reject"),
            ],
        )
    } else if run.draft == Some(DocKind::Spec)
        && run.stage == SpecStage::Done
        && panel.detail.as_ref().is_some_and(|d| d.spec.is_some())
    {
        (
            el(),
            vec![
                Button::new("Run this spec")
                    .variant(ButtonVariant::Contrast)
                    .on_press(|s: &mut AppState| s.run_drafted_spec())
                    .build(k)
                    .key("spec-run-drafted"),
            ],
        )
    } else {
        return panel.error.as_ref().map(|error| {
            col()
                .key("spec-decision")
                .w_full()
                .px(ds::SPACE_7)
                .py(ds::SPACE_5)
                .child(error_line(k, error))
        });
    };
    Some(
        col()
            .key("spec-decision")
            .w_full()
            .px(ds::SPACE_7)
            .py(ds::SPACE_5)
            .gap(ds::SPACE_4)
            .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
            .child(field)
            .child(
                row()
                    .w_full()
                    .gap(ds::SPACE_4)
                    .items_center()
                    .child(match &panel.error {
                        Some(error) => error_line(k, error).grow(1.0).min_w(0.0),
                        None => el().grow(1.0),
                    })
                    .children(buttons),
            ),
    )
}

fn error_line(k: &Kit, error: &str) -> El {
    text(error.to_owned())
        .key("spec-error")
        .role("alert")
        .font(k.ty.small)
        .color(k.c.danger.fg)
        .wrap()
}

fn missing(k: &Kit, message: String) -> El {
    col()
        .key("spec-run-empty")
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .child(
            crate::ds::Empty::new("spec-run-missing", message)
                .why("Open it again from the project's Needs you list.")
                .build(k),
        )
}

/// One spec run in the centre: what its gate shows on the left, what to weigh
/// on the right, and the decision pinned underneath.
pub fn page(s: &AppState, k: &Kit) -> El {
    let Some(panel) = &s.spec_panel else {
        return missing(k, "No spec run is open.".into());
    };
    let Some(run) = live_run(s, panel.run) else {
        return missing(
            k,
            panel
                .load_error
                .clone()
                .unwrap_or_else(|| "This spec run is no longer listed.".into()),
        );
    };
    let roles = crate::theme::roles(k);
    let (main, rail) = match (&panel.detail, &panel.load_error) {
        (_, Some(error)) => (
            text(error.clone())
                .key("spec-load-error")
                .role("alert")
                .font(k.ty.small)
                .color(k.c.danger.fg)
                .wrap(),
            None,
        ),
        (Some(detail), None) => (
            stage_main(k, panel, run, detail),
            stage_rail(k, &roles, panel, run, detail),
        ),
        (None, None) => (faint(k, "Reading the run…"), None),
    };
    let attention = run.attention.as_ref().map(|attention| {
        row()
            .key("spec-attention")
            .w_full()
            .px(ds::SPACE_7)
            .py(ds::SPACE_4)
            .gap(ds::SPACE_4)
            .items_center()
            .fill(roles.needs_you.soft)
            .child(
                rune::icon(&crate::glyphs::NEEDS_YOU, ds::ICON_SMALL).color(roles.needs_you.solid),
            )
            .child(
                text(attention.clone())
                    .role("status")
                    .font(k.ty.small)
                    .color(roles.needs_you.text)
                    .wrap()
                    .grow(1.0)
                    .min_w(0.0),
            )
    });
    let reading = col()
        .key("spec-main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .w_full()
                .max_w(READING_MAX_W)
                .self_center()
                .padding(ds::SPACE_7)
                .child(main),
        );
    let rail = rail.map(|rail| {
        col()
            .key("spec-rail")
            .w(RAIL_W)
            .h_full()
            .min_h(0.0)
            .padding(ds::SPACE_6)
            .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_weak)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(rail)
    });
    col()
        .key("spec-run-page")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head(k, &roles, run, spec_gate::gate(run.stage).is_some()))
        .children(attention)
        .child(
            row()
                .key("spec-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(reading)
                .children(rail),
        )
        .children(decision(k, panel, run))
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::spec_run::model::GateDecision;

    #[test]
    fn a_reload_in_the_same_stage_keeps_the_edits_that_approve_sends() {
        let mut store = crate::connection::fixture_store(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/snapshot.json"),
        )
        .expect("fixture snapshot decodes");
        let run = crate::test_support::spec_run(SpecStage::PlanGate, Timestamp::now());
        store.spec_runs = vec![run.clone()];
        let mut s = AppState::for_bench(
            store,
            std::sync::Arc::new(crate::connection::Metrics::default()),
            crate::terminal::SharedTerminal::new(),
        );
        s.open_spec_run(run.id);
        let detail = SpecRunDetail {
            run: run.clone(),
            spec: None,
            research: None,
            plan: Some("1. Add the route".into()),
            report: None,
            exit: None,
            planned_checks: vec![("AC-1".into(), "cargo test".into())],
            shared_checks: Vec::new(),
            manual_checks: Vec::new(),
        };
        assert!(s.apply_spec_run(run.id, Ok(Box::new(detail.clone()))));
        with_panel(&mut s, |panel| {
            panel.branch = TextEdit::new("  ");
            panel.save_gate_action = true;
            if let Some(options) = panel.options.as_mut() {
                options.delivery = Delivery::DraftPr;
            }
        });
        assert!(s.apply_spec_run(run.id, Ok(Box::new(detail))));
        let panel = s.spec_panel.as_ref().expect("the panel stays open");
        assert_eq!(
            panel.load_error, None,
            "the read cleared the missing-worker note"
        );
        assert_eq!(
            approval(panel, &run),
            Some(GateDecision::Approve {
                options: Some(SpecOptions {
                    delivery: Delivery::DraftPr,
                    ..run.options.clone()
                }),
                save_gate_action: true,
                manual_checked: Vec::new(),
                next: None,
            }),
            "an emptied branch falls back to the run's own"
        );
        assert!(!s.apply_spec_run(domain::SpecRunId::new(), Err("other".into())));
    }

    #[test]
    fn the_review_findings_fill_another_round_and_approve_sends_them() {
        let run = crate::test_support::spec_run(SpecStage::ResultGate, Timestamp::now());
        let mut panel = SpecPanel::new(run.id);
        panel.use_review_round();
        assert_eq!(panel.next, Next::Finish, "nothing to send without a review");
        panel.review_round = Some(("- [P1] src/x.rs:3 — Off by one".into(), 0));
        panel.use_review_round();
        assert_eq!(panel.next, Next::AnotherRound);
        assert_eq!(
            approval(&panel, &run),
            Some(GateDecision::Approve {
                options: None,
                save_gate_action: false,
                manual_checked: Vec::new(),
                next: Some(domain::spec_run::model::NextAction::AnotherRound {
                    text: "- [P1] src/x.rs:3 — Off by one".into()
                }),
            })
        );
    }
}
