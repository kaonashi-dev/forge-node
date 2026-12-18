//! What a spec run's gate offers and what each choice sends; the panel in
//! `spec_run_view` only draws it.

use domain::Timestamp;
use domain::spec_run::doc::{doc_block, readiness_categories};
use domain::spec_run::draft::{Rating, SpecKind, spec_block};
use domain::spec_run::model::{
    CriteriaDiff, Delivery, DocKind, GateDecision, GateKind, NextAction, Placement, Route,
    RunOutcome, SpecOptions, SpecRunView, SpecStage,
};
use domain::spec_run::schema::{CriterionState, ReportCriterion, report_block};

const EXCERPT_CHARS: usize = 160;

#[must_use]
pub fn stage_label(stage: SpecStage) -> &'static str {
    match stage {
        SpecStage::Drafting => "Drafting the spec",
        SpecStage::SpecGate => "Spec gate",
        SpecStage::Planning => "Planning",
        SpecStage::PlanGate => "Plan gate",
        SpecStage::Executing => "Coding",
        SpecStage::Verifying => "Running checks",
        SpecStage::Reviewing => "Reviewing",
        SpecStage::ResultGate => "Result gate",
        SpecStage::Done => "Done",
        SpecStage::Rejected => "Rejected",
        SpecStage::Exited => "Ended without a spec",
        _ => stage.as_str(),
    }
}

/// A draft-only run has one gate and no rounds, so its stages read as a document's.
#[must_use]
pub fn draft_stage_label(stage: SpecStage) -> &'static str {
    match stage {
        SpecStage::Drafting => "Drafting",
        SpecStage::SpecGate => "Waiting for your approval",
        SpecStage::Done => "Approved",
        SpecStage::Exited => "Ended without a document",
        other => stage_label(other),
    }
}

#[must_use]
pub fn progress(run: &SpecRunView) -> String {
    if let Some(kind) = run.draft {
        return format!("{} · {}", kind.label(), draft_stage_label(run.stage));
    }
    let stage = stage_label(run.stage);
    if run.round == 0 {
        format!("{stage} · up to {} rounds", run.options.rounds)
    } else {
        format!("{stage} · round {}/{}", run.round, run.options.rounds)
    }
}

#[must_use]
pub fn outcome_label(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Done => "Done",
        RunOutcome::DoneWithConcerns => "Done, with concerns",
        RunOutcome::NeedsDecision => "Needs your decision",
        RunOutcome::Blocked => "Blocked",
    }
}

#[must_use]
pub fn gate(stage: SpecStage) -> Option<GateKind> {
    match stage {
        SpecStage::SpecGate => Some(GateKind::Spec),
        SpecStage::PlanGate => Some(GateKind::Plan),
        SpecStage::ResultGate => Some(GateKind::Result),
        _ => None,
    }
}

/// The gate a rejection names: the current one, or any while a run that is not at a gate is
/// still open, so a run stuck outside a gate can be ended.
#[must_use]
pub fn reject_gate(stage: SpecStage) -> Option<GateKind> {
    gate(stage).or((!stage.is_closed()).then_some(GateKind::Result))
}

/// G2, and G1 on the short route, where the two gates are one.
#[must_use]
pub fn edits_options(stage: SpecStage, route: Route) -> bool {
    stage == SpecStage::PlanGate || (stage == SpecStage::SpecGate && route == Route::Short)
}

/// Whether a run updated at `updated` is newer than the read last asked for.
#[must_use]
pub fn needs_reload(asked: Option<Timestamp>, updated: Timestamp) -> bool {
    asked.is_none_or(|asked| updated > asked)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Finish,
    OpenDraftPr,
    AnotherRound,
    DiscardWorktree,
}

impl Next {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Next::Finish => "Finish",
            Next::OpenDraftPr => "Open draft PR",
            Next::AnotherRound => "Another round",
            Next::DiscardWorktree => "Discard worktree",
        }
    }
}

#[must_use]
pub fn next_choices(options: &SpecOptions) -> Vec<Next> {
    let mut out = vec![Next::Finish];
    if options.delivery == Delivery::DraftPr {
        out.push(Next::OpenDraftPr);
    }
    out.push(Next::AnotherRound);
    if matches!(options.placement, Placement::Worktree { .. }) {
        out.push(Next::DiscardWorktree);
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices<'a> {
    pub options: Option<&'a SpecOptions>,
    pub save_gate_action: bool,
    pub manual_checked: &'a [String],
    pub next: Option<Next>,
    pub reason: &'a str,
}

/// The Approve decision for `stage`, or `None` while it cannot be sent: off
/// a gate, or another round with no text for the coder.
#[must_use]
pub fn approve(stage: SpecStage, route: Route, choices: &Choices<'_>) -> Option<GateDecision> {
    let gate = gate(stage)?;
    let reason = choices.reason.trim();
    let next = match (gate, choices.next) {
        (GateKind::Result, None | Some(Next::Finish)) => Some(NextAction::Finish),
        (GateKind::Result, Some(Next::OpenDraftPr)) => Some(NextAction::OpenDraftPr),
        (GateKind::Result, Some(Next::DiscardWorktree)) => Some(NextAction::DiscardWorktree),
        (GateKind::Result, Some(Next::AnotherRound)) if reason.is_empty() => return None,
        (GateKind::Result, Some(Next::AnotherRound)) => Some(NextAction::AnotherRound {
            text: reason.to_owned(),
        }),
        _ => None,
    };
    let result = gate == GateKind::Result;
    Some(GateDecision::Approve {
        options: choices
            .options
            .filter(|_| edits_options(stage, route))
            .cloned(),
        save_gate_action: choices.save_gate_action && edits_options(stage, route),
        manual_checked: if result {
            choices.manual_checked.to_vec()
        } else {
            Vec::new()
        },
        next,
    })
}

/// Request changes or reject; the daemon refuses either without a reason.
#[must_use]
pub fn refuse(reject: bool, reason: &str) -> Option<GateDecision> {
    let reason = reason.trim();
    (!reason.is_empty()).then(|| {
        if reject {
            GateDecision::Reject {
                reason: reason.to_owned(),
            }
        } else {
            GateDecision::Changes {
                reason: reason.to_owned(),
            }
        }
    })
}

/// The placement G2 sends: a worktree keeps a branch even when the field is
/// left empty.
#[must_use]
pub fn placement(worktree: bool, branch: &str, fallback: &str) -> Placement {
    if !worktree {
        return Placement::Checkout;
    }
    let branch = branch.trim();
    Placement::Worktree {
        branch: if branch.is_empty() { fallback } else { branch }.to_owned(),
        base: None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CriterionRow {
    pub id: String,
    pub state: &'static str,
    pub proof: String,
    pub result: String,
}

#[must_use]
pub fn state_label(state: CriterionState) -> &'static str {
    match state {
        CriterionState::Met => "met",
        CriterionState::NotMet => "not met",
        CriterionState::NotVerified => "not verified",
        CriterionState::NeedsDecision => "needs decision",
    }
}

fn row(criterion: &ReportCriterion) -> CriterionRow {
    let evidence = criterion.evidence.as_ref();
    let excerpt = evidence
        .and_then(|e| e.excerpt.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| e.chars().take(EXCERPT_CHARS).collect::<String>());
    let exit = evidence
        .and_then(|e| e.exit_code)
        .map(|code| format!("exit {code}"));
    let result = match (exit, excerpt) {
        (Some(exit), Some(excerpt)) => format!("{exit} · {excerpt}"),
        (Some(text), None) | (None, Some(text)) => text,
        (None, None) => criterion.reason.clone().unwrap_or_default(),
    };
    CriterionRow {
        id: criterion.id.clone(),
        state: state_label(criterion.state),
        proof: evidence
            .and_then(|e| e.command.clone())
            .unwrap_or_else(|| "—".to_owned()),
        result,
    }
}

/// The report's criteria and its `gate` row, or nothing when the report has
/// no readable block.
#[must_use]
pub fn criteria_rows(report: &str) -> Vec<CriterionRow> {
    report_block(report).map_or_else(Vec::new, |block| {
        block
            .criteria
            .iter()
            .chain(block.gate.as_ref())
            .map(row)
            .collect()
    })
}

/// One review hypothesis as G1 shows it: what the spec did with it, and why Forge suggests it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskRow {
    pub name: String,
    pub handled: String,
    /// Covered by a criterion or declared out of scope.
    pub weighed: bool,
    pub suggested: Option<String>,
}

/// What G1 shows beside the spec: its readiness, its risks and Forge's warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftSummary {
    pub kind: Option<String>,
    /// An ADR's or technical doc's chosen option and the ones it beat.
    pub decision: Option<String>,
    pub readiness: Vec<(&'static str, &'static str)>,
    pub risks: Vec<RiskRow>,
    pub warnings: Vec<String>,
    /// `None` for a spec saved once.
    pub changes: Option<String>,
}

/// Declared risks first, in the spec's order; a suggestion the spec did not weigh follows.
#[must_use]
pub fn draft_summary(run: &SpecRunView, spec: Option<&str>) -> DraftSummary {
    if let Some(kind) = run.draft.filter(|kind| *kind != DocKind::Spec) {
        return doc_summary(run, kind, spec);
    }
    let block = spec.and_then(spec_block);
    let mut risks: Vec<RiskRow> = block
        .iter()
        .flat_map(|block| &block.risks)
        .map(|risk| RiskRow {
            name: risk.hypothesis.clone(),
            handled: risk_handling(&risk.criteria, risk.out_of_scope.as_deref()),
            weighed: !risk.criteria.is_empty()
                || risk
                    .out_of_scope
                    .as_deref()
                    .is_some_and(|why| !why.trim().is_empty()),
            suggested: None,
        })
        .collect();
    for choice in &run.suggested_risks {
        let name = choice.hypothesis.name();
        match risks.iter_mut().find(|row| row.name == name) {
            Some(row) => row.suggested = Some(choice.reason.clone()),
            None => risks.push(RiskRow {
                name: name.to_owned(),
                handled: "not weighed in the spec".to_owned(),
                weighed: false,
                suggested: Some(choice.reason.clone()),
            }),
        }
    }
    DraftSummary {
        kind: block.as_ref().map(|block| {
            match block.kind {
                SpecKind::Bug => "bug",
                SpecKind::Feature => "feature",
                SpecKind::Change => "change",
            }
            .to_owned()
        }),
        decision: None,
        readiness: block.as_ref().map_or_else(Vec::new, |block| {
            block
                .readiness
                .categories()
                .into_iter()
                .map(|(name, rating)| (name, rating.as_str()))
                .collect()
        }),
        risks,
        warnings: run.spec_warnings.clone(),
        changes: run
            .spec_changes
            .as_ref()
            .map(|diff| changes_line(diff, "criterion")),
    }
}

/// G1 of an ADR or a technical doc: readiness in its kind's order, the choice it made, and the
/// sections the last save rewrote.
fn doc_summary(run: &SpecRunView, kind: DocKind, doc: Option<&str>) -> DraftSummary {
    let block = doc.and_then(doc_block);
    let readiness = block.as_ref().map_or_else(Vec::new, |block| {
        readiness_categories(kind)
            .iter()
            .filter_map(|name| Some((*name, block.readiness.get(*name)?.as_str())))
            .collect()
    });
    let decision = block.as_ref().map(|block| {
        let beaten: Vec<&str> = block
            .options
            .iter()
            .map(|option| option.name.trim())
            .filter(|name| *name != block.chosen.trim())
            .collect();
        format!("Chosen: {} over {}", block.chosen.trim(), beaten.join(", "))
    });
    DraftSummary {
        kind: Some(match block.as_ref().and_then(|block| block.status) {
            Some(status) => format!("{} · {}", kind.label(), status.as_str()),
            None => kind.label().to_owned(),
        }),
        decision,
        readiness,
        risks: Vec::new(),
        warnings: run.spec_warnings.clone(),
        changes: run
            .spec_changes
            .as_ref()
            .map(|diff| changes_line(diff, "section")),
    }
}

fn risk_handling(criteria: &[String], out_of_scope: Option<&str>) -> String {
    match out_of_scope.map(str::trim).filter(|why| !why.is_empty()) {
        _ if !criteria.is_empty() => format!("covered by {}", criteria.join(", ")),
        Some(why) => format!("out of scope: {why}"),
        None => "neither covered nor out of scope".to_owned(),
    }
}

/// The readiness areas still to settle, in order, and how many are already clear.
#[must_use]
pub fn open_readiness(
    readiness: &[(&'static str, &'static str)],
) -> (Vec<(&'static str, &'static str)>, usize) {
    let clear = Rating::Clear.as_str();
    let open: Vec<_> = readiness
        .iter()
        .copied()
        .filter(|(_, rating)| *rating != clear)
        .collect();
    let settled = readiness.len() - open.len();
    (open, settled)
}

#[must_use]
pub fn changes_line(diff: &CriteriaDiff, noun: &str) -> String {
    if diff.is_empty() {
        return format!("No {noun} changed since the last save.");
    }
    [
        ("Added", &diff.added),
        ("Removed", &diff.removed),
        ("Changed", &diff.changed),
    ]
    .into_iter()
    .filter(|(_, ids)| !ids.is_empty())
    .map(|(what, ids)| format!("{what} {}", ids.join(", ")))
    .collect::<Vec<_>>()
    .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g1_shows_readiness_declared_and_suggested_risks_and_the_criteria_diff() {
        let mut run = crate::test_support::spec_run(SpecStage::SpecGate, Timestamp::now());
        run.spec_warnings = vec!["AC-1 hedges (might): state what THE SYSTEM SHALL do".into()];
        run.spec_changes = Some(CriteriaDiff {
            added: vec!["AC-3".into()],
            removed: vec![],
            changed: vec!["AC-1".into(), "AC-2".into()],
        });
        run.suggested_risks = vec![
            domain::HypothesisChoice {
                hypothesis: domain::Hypothesis::RaceCondition,
                reason: "spec: lock ×2".into(),
            },
            domain::HypothesisChoice {
                hypothesis: domain::Hypothesis::MemoryDiskDrift,
                reason: "spec: cache ×1".into(),
            },
        ];
        let spec = "# x\n\n```json\n{\"schema\": \"forge.spec/v1\", \"kind\": \"bug\", \"readiness\": \
{\"scope\": \"clear\", \"data\": \"partial\", \"user_flow\": \"clear\", \"performance_security\": \"clear\", \
\"integrations\": \"clear\", \"edge_cases\": \"clear\", \"terminology\": \"clear\", \"done_signal\": \"clear\"}, \
\"reproduction\": {\"reachability\": \"automatic\"}, \"risks\": [{\"hypothesis\": \"RaceCondition\", \
\"criteria\": [\"AC-2\"]}, {\"hypothesis\": \"MigrationGap\", \"out_of_scope\": \"no schema change\"}]}\n```\n";
        let summary = draft_summary(&run, Some(spec));
        assert_eq!(summary.kind.as_deref(), Some("bug"));
        assert_eq!(summary.readiness[1], ("data", "Partial"));
        assert_eq!(summary.readiness.len(), 8);
        assert_eq!(
            open_readiness(&summary.readiness),
            (vec![("data", "Partial")], 7)
        );
        assert_eq!(
            summary.risks,
            [
                RiskRow {
                    name: "RaceCondition".into(),
                    handled: "covered by AC-2".into(),
                    weighed: true,
                    suggested: Some("spec: lock ×2".into()),
                },
                RiskRow {
                    name: "MigrationGap".into(),
                    handled: "out of scope: no schema change".into(),
                    weighed: true,
                    suggested: None,
                },
                RiskRow {
                    name: "MemoryDiskDrift".into(),
                    handled: "not weighed in the spec".into(),
                    weighed: false,
                    suggested: Some("spec: cache ×1".into()),
                },
            ]
        );
        assert_eq!(summary.warnings, run.spec_warnings);
        assert_eq!(
            summary.changes.as_deref(),
            Some("Added AC-3 · Changed AC-1, AC-2")
        );

        let bare = draft_summary(
            &crate::test_support::spec_run(SpecStage::SpecGate, Timestamp::now()),
            None,
        );
        assert_eq!(bare, DraftSummary::default());
        assert_eq!(
            changes_line(&CriteriaDiff::default(), "criterion"),
            "No criterion changed since the last save."
        );
    }

    #[test]
    fn g1_of_an_adr_shows_its_status_choice_and_own_readiness() {
        let mut run = crate::test_support::spec_run(SpecStage::SpecGate, Timestamp::now());
        run.draft = Some(DocKind::Adr);
        run.spec_changes = Some(CriteriaDiff {
            changed: vec!["Decision".into()],
            ..CriteriaDiff::default()
        });
        let adr = "# x\n\n```json\n{\"schema\": \"forge.doc/v1\", \"kind\": \"adr\", \"status\": \"proposed\", \
\"readiness\": {\"terminology\": \"clear\", \"context\": \"partial\"}, \
\"options\": [{\"name\": \"Keep the scan\"}, {\"name\": \"TTL cache\"}], \"chosen\": \"TTL cache\"}\n```\n";
        let summary = draft_summary(&run, Some(adr));
        assert_eq!(summary.kind.as_deref(), Some("ADR · proposed"));
        assert_eq!(
            summary.decision.as_deref(),
            Some("Chosen: TTL cache over Keep the scan")
        );
        assert_eq!(
            summary.readiness,
            [("context", "Partial"), ("terminology", "Clear")],
            "in the kind's order, not the block's"
        );
        assert!(summary.risks.is_empty());
        assert_eq!(summary.changes.as_deref(), Some("Changed Decision"));
        assert_eq!(progress(&run), "ADR · Waiting for your approval");
    }

    fn options(placement: Placement, delivery: Delivery) -> SpecOptions {
        SpecOptions {
            placement,
            delivery,
            rounds: 2,
            forge_review: true,
            session_per_stage: false,
            publish_spec: false,
            publish_report: false,
            checks_offline: false,
        }
    }

    fn worktree() -> Placement {
        Placement::Worktree {
            branch: "spec/x".into(),
            base: None,
        }
    }

    #[test]
    fn an_open_run_can_be_rejected_outside_a_gate_and_a_closed_one_cannot() {
        assert_eq!(reject_gate(SpecStage::PlanGate), Some(GateKind::Plan));
        assert_eq!(reject_gate(SpecStage::Executing), Some(GateKind::Result));
        assert_eq!(gate(SpecStage::Executing), None);
        assert_eq!(reject_gate(SpecStage::Done), None);
    }

    #[test]
    fn the_result_gate_offers_a_draft_pr_and_a_discard_only_when_they_apply() {
        assert_eq!(
            next_choices(&options(Placement::Checkout, Delivery::NoCommit)),
            [Next::Finish, Next::AnotherRound]
        );
        assert_eq!(
            next_choices(&options(worktree(), Delivery::DraftPr)),
            [
                Next::Finish,
                Next::OpenDraftPr,
                Next::AnotherRound,
                Next::DiscardWorktree
            ]
        );
    }

    #[test]
    fn options_travel_only_where_the_gate_decides_them() {
        let edited = options(Placement::Checkout, Delivery::Commit);
        let choices = Choices {
            options: Some(&edited),
            save_gate_action: true,
            manual_checked: &["Log in by hand".to_owned()],
            next: None,
            reason: "",
        };
        assert_eq!(
            approve(SpecStage::PlanGate, Route::Standard, &choices),
            Some(GateDecision::Approve {
                options: Some(edited.clone()),
                save_gate_action: true,
                manual_checked: Vec::new(),
                next: None,
            })
        );
        assert_eq!(
            approve(SpecStage::SpecGate, Route::Standard, &choices),
            Some(GateDecision::Approve {
                options: None,
                save_gate_action: false,
                manual_checked: Vec::new(),
                next: None,
            })
        );
        assert!(
            matches!(
                approve(SpecStage::SpecGate, Route::Short, &choices),
                Some(GateDecision::Approve {
                    options: Some(_),
                    ..
                })
            ),
            "the short route decides the plan at the spec gate"
        );
        assert_eq!(
            approve(SpecStage::Executing, Route::Standard, &choices),
            None
        );
    }

    #[test]
    fn another_round_needs_text_and_carries_it_with_the_manual_checks() {
        let checked = ["Log in by hand".to_owned()];
        let mut choices = Choices {
            manual_checked: &checked,
            next: Some(Next::AnotherRound),
            reason: "  ",
            ..Choices::default()
        };
        assert_eq!(
            approve(SpecStage::ResultGate, Route::Standard, &choices),
            None
        );
        choices.reason = " Cover the empty list ";
        assert_eq!(
            approve(SpecStage::ResultGate, Route::Standard, &choices),
            Some(GateDecision::Approve {
                options: None,
                save_gate_action: false,
                manual_checked: checked.to_vec(),
                next: Some(NextAction::AnotherRound {
                    text: "Cover the empty list".into()
                }),
            })
        );
        choices.next = None;
        assert!(matches!(
            approve(SpecStage::ResultGate, Route::Standard, &choices),
            Some(GateDecision::Approve {
                next: Some(NextAction::Finish),
                ..
            })
        ));
    }

    #[test]
    fn changes_and_reject_need_a_reason() {
        assert_eq!(refuse(false, " \n"), None);
        assert_eq!(
            refuse(true, " too broad "),
            Some(GateDecision::Reject {
                reason: "too broad".into()
            })
        );
        assert_eq!(
            refuse(false, "split AC-2"),
            Some(GateDecision::Changes {
                reason: "split AC-2".into()
            })
        );
    }

    #[test]
    fn a_worktree_never_loses_its_branch_and_a_read_is_asked_once_per_update() {
        assert_eq!(placement(false, "spec/x", "spec/y"), Placement::Checkout);
        assert_eq!(
            placement(true, "  ", "spec/y"),
            Placement::Worktree {
                branch: "spec/y".into(),
                base: None
            }
        );
        let earlier = Timestamp::now();
        let later = Timestamp(earlier.0 + std::time::Duration::from_secs(1));
        assert!(needs_reload(None, earlier));
        assert!(needs_reload(Some(earlier), later));
        assert!(!needs_reload(Some(later), later));
        assert!(!needs_reload(Some(later), earlier));
    }

    #[test]
    fn progress_names_the_round_once_one_has_started() {
        let mut run = crate::test_support::spec_run(SpecStage::Planning, Timestamp::now());
        assert_eq!(progress(&run), "Planning · up to 3 rounds");
        run.stage = SpecStage::Executing;
        run.round = 2;
        assert_eq!(progress(&run), "Coding · round 2/3");
    }

    #[test]
    fn the_criteria_table_reads_the_report_block_and_its_gate() {
        let report = r#"# Report

```json
{"schema": "forge.spec_run/v1",
 "criteria": [
   {"id": "AC-1", "state": "met",
    "evidence": {"command": "cargo test -p x", "exit_code": 0, "excerpt": "1 passed"}},
   {"id": "AC-2", "state": "not_verified", "reason": "needs a browser"}
 ],
 "gate": {"id": "gate", "state": "not_met",
          "evidence": {"command": "scripts/dev check", "exit_code": 101}}}
```
"#;
        assert_eq!(
            criteria_rows(report),
            [
                CriterionRow {
                    id: "AC-1".into(),
                    state: "met",
                    proof: "cargo test -p x".into(),
                    result: "exit 0 · 1 passed".into(),
                },
                CriterionRow {
                    id: "AC-2".into(),
                    state: "not verified",
                    proof: "—".into(),
                    result: "needs a browser".into(),
                },
                CriterionRow {
                    id: "gate".into(),
                    state: "not met",
                    proof: "scripts/dev check".into(),
                    result: "exit 101".into(),
                },
            ]
        );
        assert!(criteria_rows("no block here").is_empty());
    }
}
