use domain::{DiffStatus, Severity};

use super::*;

fn file(path: &str, patch: &str) -> DiffFile {
    DiffFile {
        path: path.into(),
        status: DiffStatus::Modified,
        additions: 1,
        deletions: 0,
        binary: false,
        truncated: false,
        patch: patch.into(),
    }
}

fn names(choices: &[HypothesisChoice]) -> Vec<Hypothesis> {
    choices.iter().map(|choice| choice.hypothesis).collect()
}

#[test]
fn the_default_order_leads_with_what_any_change_can_fall_into() {
    use Hypothesis as H;
    let quiet = [file("src/total.rs", "+    price + qty\n")];
    let order = |size| names(&select(size, &[], &quiet, false));
    assert_eq!(order(1), [H::BrokenContract]);
    assert_eq!(
        order(3),
        [H::BrokenContract, H::CrossLayerMismatch, H::MissingTest]
    );
    assert_eq!(
        order(8),
        [
            H::BrokenContract,
            H::CrossLayerMismatch,
            H::MissingTest,
            H::ErrorSwallow,
            H::MissingValidation,
            H::LifecycleCancelRetry,
            H::TransitionCleanup,
            H::MemoryDiskDrift
        ],
        "no stated intent leaves nothing for IntentGap to check"
    );
    assert_eq!(order(0).len(), 1);
    assert_eq!(order(20).len(), 8);
    assert!(select(3, &[], &quiet, false)
        .iter()
        .all(|choice| choice.reason == HypothesisChoice::DEFAULT_ORDER));
    for states_intent in [false, true] {
        let chosen = names(&select(MAX_AGENTS, &[], &quiet, states_intent));
        for narrow in [
            H::AuthBypass,
            H::RaceCondition,
            H::UntrustedRepoInput,
            H::MigrationGap,
            H::RetryNesting,
        ] {
            assert!(
                !chosen.contains(&narrow),
                "{narrow:?} comes in by signal only"
            );
        }
    }
    let mut every: Vec<Hypothesis> = ORDER.to_vec();
    every.sort();
    let mut all = Hypothesis::ALL.to_vec();
    all.sort();
    assert_eq!(every, all, "the order names each hypothesis once");
}

#[test]
fn a_stated_intent_puts_intent_gap_first_ahead_of_the_signals() {
    use Hypothesis as H;
    let quiet = [file("src/total.rs", "+    price + qty\n")];
    let chosen = select(3, &[], &quiet, true);
    assert_eq!(
        names(&chosen),
        [H::IntentGap, H::BrokenContract, H::CrossLayerMismatch]
    );
    assert_eq!(chosen[0].reason, HypothesisChoice::STATED_INTENT);
    assert_eq!(names(&select(1, &[], &quiet, true)), [H::IntentGap]);

    let cancel = [file(
        "src/worker.rs",
        &added(&["if cancelled { abort(); }", "flag.store(cancelled);"]),
    )];
    assert_eq!(
        names(&select(3, &[], &cancel, true)),
        [H::IntentGap, H::LifecycleCancelRetry, H::BrokenContract]
    );
    assert_eq!(
        names(&select(3, &[], &cancel, false)),
        [
            H::LifecycleCancelRetry,
            H::BrokenContract,
            H::CrossLayerMismatch
        ]
    );
}

#[test]
fn explicit_hypotheses_override_the_size() {
    use Hypothesis as H;
    for states_intent in [false, true] {
        assert_eq!(
            names(&select(
                3,
                &[H::MigrationGap, H::MigrationGap, H::DeadCode],
                &[file("src/lock.rs", "+let guard = state.lock();\n")],
                states_intent
            )),
            [H::MigrationGap, H::DeadCode],
            "a request is taken as given, intent or not"
        );
    }
    assert_eq!(select(1, &ORDER, &[], false).len(), MAX_AGENTS);
    assert_eq!(count(1, &ORDER), MAX_AGENTS);
    assert_eq!(count(3, &[H::DeadCode, H::DeadCode]), 1);
    assert!(select(1, &[H::DeadCode], &[], true)
        .iter()
        .all(|choice| choice.reason == HypothesisChoice::REQUESTED));
}

#[test]
fn a_slice_is_the_files_matching_the_hypothesis_or_else_every_file() {
    let files = [
        file("src/worker.rs", "+let guard = state.lock();\n"),
        file("db/migrations/2.sql", "+ALTER TABLE users ADD COLUMN x;\n"),
        file("README.md", "+words\n"),
    ];
    let plan = plan(
        &[
            Hypothesis::RaceCondition,
            Hypothesis::MigrationGap,
            Hypothesis::DeadCode,
        ],
        &files,
    );
    assert_eq!(plan.agents[0].slice_paths, ["src/worker.rs"]);
    assert_eq!(plan.agents[1].slice_paths, ["db/migrations/2.sql"]);
    assert_eq!(
        plan.agents[2].slice_paths.len(),
        3,
        "nothing matched: every file"
    );
    assert_eq!(
        plan.agents[0].extra_instructions,
        instruction(Hypothesis::RaceCondition)
    );
}

#[test]
fn a_slice_file_names_its_files_redacted_and_the_prompt_asks_for_v2() {
    let spec = AgentSpec {
        hypothesis: Hypothesis::ErrorSwallow,
        slice_paths: vec!["src/ghp_0123456789abcdefghijklmnopqrstuvwxyz.rs".into()],
        extra_instructions: instruction(Hypothesis::ErrorSwallow).into(),
    };
    let text = slice_file(&spec, "n0nce");
    assert!(text.starts_with("# Hypothesis: ErrorSwallow\n"));
    assert!(
        text.contains("<slice-n0nce>\n- src/«redacted».rs\n</slice-n0nce>"),
        "{text}"
    );
    let resolved = review::resolve(
        &review::Config::default(),
        &[],
        &review::builtins(),
        None,
        None,
        None,
    )
    .expect("standard");
    let prompt = prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice-ErrorSwallow.md".as_ref(),
        &spec,
        "n0nce",
    );
    assert!(
        prompt.contains("\"schema\":\"forge.review/v2\""),
        "{prompt}"
    );
    assert!(prompt.contains("\"hypothesis\":\"ErrorSwallow\""));
    assert!(prompt.contains("\"patterns\":[]"));
    assert!(!prompt.contains("\"diagram\""));
    assert!(prompt.contains("/p/slice-ErrorSwallow.md"));
    assert!(prompt.contains("Do not emit `diagrams` or `pr_confidence`"));
    assert!(prompt.contains("A finding without `reachability` is dropped."));
    assert!(prompt.contains("\"reachability\":{\"kind\""));
    assert!(
        prompt.contains(
            "Read <intent-n0nce> too and judge your hypothesis by what the change is for"
        ),
        "{prompt}"
    );
    assert!(prompt.contains("only when a ErrorSwallow defect is why"));

    let gap = AgentSpec {
        hypothesis: Hypothesis::IntentGap,
        slice_paths: Vec::new(),
        extra_instructions: instruction(Hypothesis::IntentGap).into(),
    };
    let own = super::prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice-IntentGap.md".as_ref(),
        &gap,
        "n0nce",
    );
    assert!(own.contains("every claim in <intent-n0nce> is yours to check"));
    assert!(!own.contains("Read <intent-n0nce> too"));
}

fn finding(fingerprint: &str, severity: Severity, rule: Option<&str>) -> Finding {
    Finding {
        id: 9,
        fingerprint: fingerprint.into(),
        path: "src/a.rs".into(),
        line: Some(1),
        end_line: None,
        severity,
        category: "logic".into(),
        rule_id: rule.map(str::to_owned),
        confidence: 0.9,
        title: "t".into(),
        body: "b".into(),
        evidence: "e".into(),
        suggestion: None,
        lineage: domain::Lineage::New,
        reaction: None,
        hypothesis: None,
        kb_ref: None,
        reachability: None,
    }
}

fn validated(findings: Vec<Finding>) -> AgentAnswer {
    AgentAnswer::Validated(review::Validated {
        summary: "s".into(),
        findings,
        invalid_anchors: 0,
        unverified: 0,
        without_reachability: 0,
        total: 0,
        low_confidence: 0,
        trimmed: 0,
        suppressed: 0,
        withheld: Vec::new(),
    })
}

#[test]
fn the_same_fingerprint_keeps_the_more_severe_and_then_the_ruled_one() {
    let out = consolidate(
        vec![
            (
                Hypothesis::AuthBypass,
                validated(vec![
                    finding("f1", Severity::P2, None),
                    finding("f2", Severity::P1, None),
                ]),
            ),
            (
                Hypothesis::BrokenContract,
                validated(vec![
                    finding("f1", Severity::P1, None),
                    finding("f2", Severity::P1, Some("rule")),
                ]),
            ),
            (Hypothesis::ErrorSwallow, validated(Vec::new())),
        ],
        40,
    )
    .expect("answered");
    assert_eq!(out.findings.len(), 2);
    let f1 = out
        .findings
        .iter()
        .find(|f| f.fingerprint == "f1")
        .expect("f1");
    assert_eq!(
        (f1.severity, f1.hypothesis),
        (Severity::P1, Some(Hypothesis::BrokenContract))
    );
    let f2 = out
        .findings
        .iter()
        .find(|f| f.fingerprint == "f2")
        .expect("f2");
    assert_eq!(f2.rule_id.as_deref(), Some("rule"));
    assert_eq!(
        out.findings.iter().map(|f| f.id).collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(out
        .notes
        .contains(&"hypothesis discarded: ErrorSwallow".to_owned()));
    assert_eq!(out.covered, [Hypothesis::BrokenContract]);
}

#[test]
fn a_rejected_agent_is_a_note_and_max_findings_applies_once() {
    let out = consolidate(
        vec![
            (
                Hypothesis::AuthBypass,
                AgentAnswer::Uncovered("timed out".into()),
            ),
            (
                Hypothesis::BrokenContract,
                validated(vec![
                    finding("a", Severity::P2, None),
                    finding("b", Severity::P0, None),
                ]),
            ),
            (
                Hypothesis::ErrorSwallow,
                validated(vec![finding("c", Severity::P1, None)]),
            ),
        ],
        2,
    )
    .expect("answered");
    assert_eq!(
        out.findings
            .iter()
            .map(|f| f.fingerprint.as_str())
            .collect::<Vec<_>>(),
        ["b", "c"]
    );
    assert!(out
        .notes
        .iter()
        .any(|n| n == "hypothesis_uncovered: AuthBypass: timed out"));
    assert!(
        out.withheld.contains(&"a".to_owned()),
        "the cut one is withheld, not resolved"
    );
    assert!(consolidate(
        vec![(Hypothesis::AuthBypass, AgentAnswer::Uncovered("x".into()))],
        40
    )
    .is_none());
}

fn added(lines: &[&str]) -> String {
    lines.iter().map(|line| format!("+{line}\n")).collect()
}

#[test]
fn the_diffs_signals_choose_before_the_default_order() {
    use Hypothesis as H;
    let files = [file(
        "src/worker.rs",
        &added(&[
            "let cancelled = Arc::new(AtomicBool::new(false));",
            "if cancel_requested { return; }",
            "impl Drop for Guard { fn drop(&mut self) {} }",
            "self.pending_reads.clear();",
            "pending.push(read);",
            "let guard = state.lock();",
            "let other = shared.lock();",
        ]),
    )];
    let chosen = select(3, &[], &files, false);
    assert_eq!(
        names(&chosen),
        [
            H::LifecycleCancelRetry,
            H::TransitionCleanup,
            H::RaceCondition
        ],
        "a tie goes to the default order: {chosen:?}"
    );
    assert_eq!(
        chosen[0].reason, "diff: cancel ×1, cancelled ×1, drop ×1",
        "three lines, each counted once per signal: {chosen:?}"
    );
    assert_eq!(chosen[1].reason, "diff: pending ×2");
    assert_eq!(chosen[2].reason, "diff: lock ×2");
    let more = select(5, &[], &files, false);
    assert_eq!(
        names(&more)[3..],
        [H::BrokenContract, H::CrossLayerMismatch],
        "the rest is the default order"
    );
    assert_eq!(more[3].reason, HypothesisChoice::DEFAULT_ORDER);
}

#[test]
fn signals_are_whole_identifier_words_and_paths_weigh_like_two_lines() {
    use Hypothesis as H;
    let words = [file(
        "src/a.rs",
        &added(&["let block = clock.capture();", "let blocked = 1;"]),
    )];
    assert_eq!(
        names(&select(1, &[], &words, false)),
        [H::BrokenContract],
        "`block`, `clock` and `capture` name no signal"
    );
    let path = [file("db/migrations/2.sql", "+-- nothing\n")];
    let chosen = select(1, &[], &path, false);
    assert_eq!(
        names(&chosen),
        [H::MemoryDiskDrift],
        "a tie with MigrationGap goes to the default order: {chosen:?}"
    );
    assert_eq!(chosen[0].reason, "diff: migrations ×1");
    let once = [file("src/a.rs", "+let guard = state.lock();\n")];
    assert_eq!(
        names(&select(1, &[], &once, false)),
        [H::BrokenContract],
        "one line is below the threshold"
    );
    let camel = [file(
        "src/a.rs",
        &added(&["fetchPendingReads();", "on_reconnect(pending);"]),
    )];
    assert_eq!(
        names(&select(1, &[], &camel, false)),
        [H::TransitionCleanup]
    );
}

#[test]
fn only_the_first_scored_lines_are_read() {
    use Hypothesis as H;
    let mut lines = vec!["let x = 1;"; MAX_SCORED_LINES];
    lines.extend(["mutex.lock();", "thread::spawn(f);"]);
    let late = [file("src/a.rs", &added(&lines))];
    assert_eq!(names(&select(1, &[], &late, false)), [H::BrokenContract]);
}

#[test]
fn every_hypothesis_has_its_own_instruction_and_keywords() {
    let fallback = "Look for defects the change introduces.";
    for hypothesis in Hypothesis::ALL {
        assert_ne!(instruction(hypothesis), fallback, "{hypothesis:?}");
        if hypothesis != Hypothesis::IntentGap {
            assert!(!keywords(hypothesis).is_empty(), "{hypothesis:?}");
        }
    }
    let files = [file("src/a.rs", "+x\n"), file("src/b.rs", "+y\n")];
    assert_eq!(
        plan(&[Hypothesis::IntentGap], &files).agents[0].slice_paths,
        ["src/a.rs", "src/b.rs"],
        "a stated behaviour can live in any file, so IntentGap starts from all of them"
    );
    let lifecycle = plan(
        &[
            Hypothesis::LifecycleCancelRetry,
            Hypothesis::UntrustedRepoInput,
        ],
        &[
            file("src/cancel.rs", "+flag.store(true);\n"),
            file("src/fs.rs", "+std::os::unix::fs::symlink(a, b);\n"),
        ],
    );
    assert_eq!(lifecycle.agents[0].slice_paths, ["src/cancel.rs"]);
    assert_eq!(lifecycle.agents[1].slice_paths, ["src/fs.rs"]);
}

#[test]
fn a_spec_source_suggests_the_risks_its_words_and_paths_name() {
    let source = "Cancel the fetch when the tab closes.\nThe retry must not run after a cancel.\n\
Keep the cache across a restart.";
    let chosen = suggest(source, &["crates/daemon/src/cache.rs".to_owned()], 2);
    let names: Vec<&str> = chosen.iter().map(|c| c.hypothesis.name()).collect();
    assert_eq!(names, ["MemoryDiskDrift", "LifecycleCancelRetry"]);
    assert_eq!(chosen[0].reason, "spec: cache ×2, restart ×1");
    assert!(suggest("Rename the button label.", &[], 4).is_empty());
}
