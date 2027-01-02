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
    choices
        .iter()
        .map(|choice| choice.hypothesis.clone())
        .collect()
}

#[test]
fn the_default_order_leads_with_what_any_change_can_fall_into() {
    use Hypothesis as H;
    let quiet = [file("src/total.rs", "+    price + qty\n")];
    let order = |size| names(&select(size, &[], &quiet, false, &[], &[]));
    assert_eq!(order(1), [H::Correctness]);
    assert_eq!(
        order(3),
        [H::Correctness, H::BrokenContract, H::CrossLayerMismatch]
    );
    assert_eq!(
        order(8),
        [
            H::Correctness,
            H::BrokenContract,
            H::CrossLayerMismatch,
            H::MissingTest,
            H::ErrorSwallow,
            H::MissingValidation,
            H::LifecycleCancelRetry,
            H::TransitionCleanup
        ],
        "no stated intent leaves nothing for IntentGap to check"
    );
    assert_eq!(order(0).len(), 1);
    assert_eq!(order(20).len(), 8);
    let chosen = select(3, &[], &quiet, false, &[], &[]);
    assert_eq!(chosen[0].reason, HypothesisChoice::GENERALIST);
    assert!(chosen[1..]
        .iter()
        .all(|choice| choice.reason == HypothesisChoice::DEFAULT_ORDER));
    for states_intent in [false, true] {
        let chosen = names(&select(MAX_AGENTS, &[], &quiet, states_intent, &[], &[]));
        for narrow in [
            H::AuthBypass,
            H::RaceCondition,
            H::UntrustedRepoInput,
            H::MigrationGap,
            H::RetryNesting,
            H::MoneyFlow,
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
    let chosen = select(3, &[], &quiet, true, &[], &[]);
    assert_eq!(
        names(&chosen),
        [H::IntentGap, H::Correctness, H::BrokenContract]
    );
    assert_eq!(chosen[0].reason, HypothesisChoice::STATED_INTENT);
    assert_eq!(chosen[1].reason, HypothesisChoice::GENERALIST);
    assert_eq!(
        names(&select(1, &[], &quiet, true, &[], &[])),
        [H::IntentGap]
    );

    let cancel = [file(
        "src/worker.rs",
        &added(&["if cancelled { abort(); }", "flag.store(cancelled);"]),
    )];
    assert_eq!(
        names(&select(3, &[], &cancel, true, &[], &[])),
        [H::IntentGap, H::Correctness, H::LifecycleCancelRetry]
    );
    assert_eq!(
        names(&select(3, &[], &cancel, false, &[], &[])),
        [H::Correctness, H::LifecycleCancelRetry, H::BrokenContract]
    );
}

#[test]
fn a_removed_column_keeps_a_data_reviewer_even_when_the_router_prefers_another_risk() {
    let files = [file(
        "src/account.ts",
        "-@Column()\n-tenantId: string;\n+lock();\n+lock();",
    )];
    let choices = select(3, &[], &files, true, &[], &[]);
    assert_eq!(
        names(&choices),
        [
            Hypothesis::IntentGap,
            Hypothesis::Correctness,
            Hypothesis::MigrationGap
        ]
    );
    assert!(router::Request::new(&choices, &files, &[]).is_none());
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
                states_intent,
                &[],
                &[]
            )),
            [H::MigrationGap, H::DeadCode],
            "a request is taken as given, intent or not"
        );
    }
    assert_eq!(select(1, &ORDER, &[], false, &[], &[]).len(), MAX_AGENTS);
    assert_eq!(count(1, &ORDER), MAX_AGENTS);
    assert_eq!(count(3, &[H::DeadCode, H::DeadCode]), 1);
    assert!(select(1, &[H::DeadCode], &[], true, &[], &[])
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
        &[],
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
        instruction(&Hypothesis::RaceCondition)
    );
}

#[test]
fn a_slice_file_names_its_files_redacted_and_the_prompt_asks_for_v2() {
    let spec = AgentSpec {
        hypothesis: Hypothesis::ErrorSwallow,
        slice_paths: vec!["src/ghp_0123456789abcdefghijklmnopqrstuvwxyz.rs".into()],
        extra_instructions: instruction(&Hypothesis::ErrorSwallow).into(),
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
        &[Hypothesis::IntentGap, Hypothesis::ErrorSwallow],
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
    let step3 = prompt
        .find("3. Read <intent-n0nce> to find the code paths that carry the stated behaviours")
        .expect("step 3");
    let no_audit = prompt
        .find("Do not audit the claims (the IntentGap reviewer does)")
        .expect("no audit");
    let why = prompt
        .find(
            "report a claimed behaviour missing or partial only when a ErrorSwallow defect is why",
        )
        .expect("why");
    let hunt = prompt.find("4. Hunt for defects").expect("step 4");
    assert!(step3 < no_audit && no_audit < why && why < hunt, "{prompt}");
    assert!(prompt.contains("`summary` opens with one line giving your hypothesis' result"));
    assert!(
        !prompt.contains("against the intent, such as"),
        "only the IntentGap reviewer gives a verdict on the intent: {prompt}"
    );
    assert!(!prompt.contains("3. Validate the change against its intent."));

    let gap = AgentSpec {
        hypothesis: Hypothesis::IntentGap,
        slice_paths: Vec::new(),
        extra_instructions: instruction(&Hypothesis::IntentGap).into(),
    };
    let own = super::prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice-IntentGap.md".as_ref(),
        &gap,
        "n0nce",
        &[Hypothesis::IntentGap],
    );
    let validate = own
        .find("3. Validate the change against its intent.")
        .expect("step 3");
    let skip = own
        .find("4. Skip this step: step 3 is your whole hunt")
        .expect("step 4 skipped");
    assert!(validate < skip, "{own}");
    assert!(!own.contains("4. Hunt for defects"));
    assert!(own.contains(
        "`summary` opens with one line that judges the implementation against the intent"
    ));
    assert!(own.contains("\"hypothesis\":\"IntentGap\""));
    assert!(
        own.contains(
            "anchored on the changed line where it enters the change (the new field, flag, \
             handler or call) with `evidence` copied from that line, and in `body` quote the \
             claim and name the layer it never reached. A claim with no changed line to anchor \
             on goes in `summary`."
        ),
        "a gap in an untouched layer would otherwise fail validation: {own}"
    );

    let unaudited = super::prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice-ErrorSwallow.md".as_ref(),
        &spec,
        "n0nce",
        &[Hypothesis::ErrorSwallow],
    );
    assert!(unaudited.contains("Do not audit the claims: hunt your hypothesis"));
    assert!(!unaudited.contains("IntentGap reviewer"));
    assert!(
        unaudited.contains("Report only findings that fit your hypothesis or break a rule"),
        "with no generalist, a rule nobody's hypothesis covers still has a reviewer"
    );
}

#[test]
fn a_generalist_owns_the_rules_and_reports_what_no_specialist_covers() {
    let resolved = review::resolve(
        &review::Config::default(),
        &[],
        &review::builtins(),
        None,
        None,
        None,
    )
    .expect("standard");
    let swarm = [
        Hypothesis::IntentGap,
        Hypothesis::Correctness,
        Hypothesis::ErrorSwallow,
    ];
    let files = [file("src/a.rs", "+x\n"), file("src/b.rs", "+y\n")];
    let agents = plan(&swarm, &files, &[]).agents;
    let rules = "Check the change against each rule in <rules-n0nce>.";
    let text = |spec: &AgentSpec| {
        prompt(
            &resolved,
            "/p/pack.md".as_ref(),
            "/p/slice.md".as_ref(),
            spec,
            "n0nce",
            &swarm,
        )
    };

    let general = &agents[1];
    assert_eq!(general.slice_paths, ["src/a.rs", "src/b.rs"]);
    let general = text(general);
    assert!(general.contains(rules));
    assert!(general.contains("4. Hunt for defects"));
    assert!(general.contains("Do not audit the claims (the IntentGap reviewer does)"));
    assert!(general.contains("including one a specialist's hypothesis covers"));
    assert!(general.contains("\"hypothesis\":\"Correctness\""));

    let specialist = text(&agents[2]);
    assert!(!specialist.contains(rules), "{specialist}");
    assert!(specialist.contains("the Correctness reviewer covers everything else and the rules"));
}

#[test]
fn intent_gap_audits_only_a_stated_intent_with_logic_enabled() {
    use Hypothesis as H;
    let mut resolved = review::resolve(
        &review::Config::default(),
        &[],
        &review::builtins(),
        None,
        None,
        None,
    )
    .expect("standard");
    assert!(audits_intent(&resolved, true));
    assert!(!audits_intent(&resolved, false));

    resolved.categories = review::Categories([false, true, false, false, false]);
    assert!(
        !audits_intent(&resolved, true),
        "validation would drop every logic gap it reports"
    );
    let quiet = [file("src/total.rs", "+    price + qty\n")];
    assert_eq!(
        names(&select(
            2,
            &[],
            &quiet,
            audits_intent(&resolved, true),
            &[],
            &[]
        )),
        [H::Correctness, H::BrokenContract]
    );
}

fn finding(fingerprint: &str, severity: Severity, rule: Option<&str>) -> Finding {
    Finding {
        id: 9,
        fingerprint: fingerprint.into(),
        path: "src/a.rs".into(),
        line: None,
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
        decision: None,
        decision_reason: None,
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
fn the_generalist_and_a_specialist_on_the_same_lines_are_one_finding() {
    let at = |fingerprint: &str, severity, line, end_line| Finding {
        line: Some(line),
        end_line,
        ..finding(fingerprint, severity, None)
    };
    let out = consolidate(
        vec![
            (
                Hypothesis::Correctness,
                validated(vec![at("general", Severity::P2, 10, Some(12))]),
            ),
            (
                Hypothesis::ErrorSwallow,
                validated(vec![
                    at("swallow", Severity::P1, 12, None),
                    at("elsewhere", Severity::P1, 40, None),
                ]),
            ),
        ],
        40,
    )
    .expect("answered");
    let kept: Vec<(&str, Option<Hypothesis>)> = out
        .findings
        .iter()
        .map(|f| (f.fingerprint.as_str(), f.hypothesis.clone()))
        .collect();
    assert_eq!(
        kept,
        [
            ("swallow", Some(Hypothesis::ErrorSwallow)),
            ("elsewhere", Some(Hypothesis::ErrorSwallow))
        ],
        "different evidence for one defect is still one finding, the more severe kept"
    );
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
        (f1.severity, f1.hypothesis.clone()),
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
            "on_reconnect();",
            "let guard = state.lock();",
            "thread::spawn(worker);",
        ]),
    )];
    let chosen = select(4, &[], &files, false, &[], &[]);
    assert_eq!(
        names(&chosen),
        [
            H::Correctness,
            H::LifecycleCancelRetry,
            H::TransitionCleanup,
            H::RaceCondition
        ],
        "a tie goes to the default order: {chosen:?}"
    );
    assert_eq!(
        chosen[1].reason, "diff: cancel ×1, cancelled ×1, drop ×1",
        "three lines, each counted once per signal: {chosen:?}"
    );
    assert_eq!(chosen[2].reason, "diff: pending ×2, reconnect ×1");
    assert_eq!(chosen[3].reason, "diff: lock ×1, thread ×1, spawn ×1");
    let more = select(6, &[], &files, false, &[], &[]);
    assert_eq!(
        names(&more)[4..],
        [H::BrokenContract, H::CrossLayerMismatch],
        "the rest is the default order"
    );
    assert_eq!(more[4].reason, HypothesisChoice::DEFAULT_ORDER);
}

#[test]
fn signals_are_whole_identifier_words_and_paths_weigh_like_two_lines() {
    use Hypothesis as H;
    let words = [file(
        "src/a.rs",
        &added(&["let block = clock.capture();", "let blocked = 1;"]),
    )];
    assert_eq!(
        names(&select(2, &[], &words, false, &[], &[])),
        [H::Correctness, H::BrokenContract],
        "`block`, `clock` and `capture` name no signal"
    );
    let path = [file("db/migrations/2.sql", "+-- nothing\n")];
    assert_eq!(
        names(&select(2, &[], &path, false, &[], &[])),
        [H::Correctness, H::BrokenContract],
        "one word, even weighed as a path, picks no hypothesis"
    );
    let path = [file(
        "db/migrations/2.sql",
        "+ALTER TABLE users ADD COLUMN x;\n",
    )];
    let chosen = select(2, &[], &path, false, &[], &[]);
    assert_eq!(
        names(&chosen),
        [H::Correctness, H::MigrationGap],
        "{chosen:?}"
    );
    assert_eq!(chosen[1].reason, MODEL_CHANGE);
    let once = [file("src/a.rs", "+let guard = state.lock();\n")];
    assert_eq!(
        names(&select(2, &[], &once, false, &[], &[])),
        [H::Correctness, H::BrokenContract],
        "one line is below the threshold"
    );
    let camel = [file(
        "src/a.rs",
        &added(&["fetchPendingReads();", "on_reconnect(pending);"]),
    )];
    assert_eq!(
        names(&select(2, &[], &camel, false, &[], &[])),
        [H::Correctness, H::TransitionCleanup]
    );
}

#[test]
fn only_the_first_scored_lines_are_read() {
    use Hypothesis as H;
    let mut lines = vec!["let x = 1;"; MAX_SCORED_LINES];
    lines.extend(["mutex.lock();", "thread::spawn(f);"]);
    let late = [file("src/a.rs", &added(&lines))];
    assert_eq!(
        names(&select(2, &[], &late, false, &[], &[])),
        [H::Correctness, H::BrokenContract]
    );
}

#[test]
fn every_hypothesis_has_its_own_instruction_and_keywords() {
    let fallback = "Look for defects the change introduces.";
    for hypothesis in Hypothesis::ALL {
        assert_ne!(instruction(&hypothesis), fallback, "{hypothesis:?}");
        if !matches!(hypothesis, Hypothesis::IntentGap | Hypothesis::Correctness) {
            assert!(!keywords(&hypothesis).is_empty(), "{hypothesis:?}");
        }
    }
    let files = [file("src/a.rs", "+x\n"), file("src/b.rs", "+y\n")];
    assert_eq!(
        plan(&[Hypothesis::IntentGap], &files, &[]).agents[0].slice_paths,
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
        &[],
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

fn specialist(name: &str, signals: &[&str], always: bool) -> Specialist {
    Specialist {
        name: name.into(),
        instruction: format!("Hunt {name}."),
        signals: signals.iter().map(|word| (*word).into()).collect(),
        keywords: vec!["charge".into()],
        always,
    }
}

#[test]
fn a_repository_specialist_takes_a_reviewer_always_or_by_its_signals() {
    use Hypothesis as H;
    let repo = |name: &str| H::Repository(name.into());
    let quiet = [file("src/a.rs", "+let x = 1;\n")];
    let ledger = specialist("LedgerInvariant", &[], true);
    let chosen = select(4, &[], &quiet, true, &[], std::slice::from_ref(&ledger));
    assert_eq!(
        names(&chosen),
        [
            H::IntentGap,
            H::Correctness,
            repo("LedgerInvariant"),
            H::BrokenContract
        ]
    );
    assert_eq!(chosen[2].reason, HypothesisChoice::REPOSITORY);
    assert_eq!(
        names(&select(2, &[], &quiet, true, &[], &[ledger])),
        [H::IntentGap, H::Correctness],
        "the generalist keeps its place ahead of an always-on specialist"
    );

    let payments = specialist("Payments", &["refund", "lock"], false);
    let refunds = [file(
        "src/pay.rs",
        "+let guard = refund.lock();\n+thread::spawn(refund);\n",
    )];
    let chosen = select(
        3,
        &[],
        &refunds,
        false,
        &[],
        std::slice::from_ref(&payments),
    );
    assert_eq!(
        names(&chosen),
        [H::Correctness, repo("Payments"), H::RaceCondition],
        "a tie with a built-in goes to the repository's specialist"
    );
    assert_eq!(chosen[1].reason, "diff: refund ×2, lock ×1");
    let ledger = specialist("Ledger", &["ledger"], false);
    let posted = [file("src/l.rs", "+ledger.post();\n+ledger.close();\n")];
    assert_eq!(
        names(&select(2, &[], &posted, false, &[], &[ledger])),
        [H::Correctness, repo("Ledger")],
        "a repository reviewer's one signal word is its team's choice, so it is enough"
    );
    assert!(
        !names(&select(
            3,
            &[],
            &quiet,
            false,
            &[],
            std::slice::from_ref(&payments)
        ))
        .contains(&repo("Payments")),
        "with neither `always` nor a signal, only a request brings it in"
    );
    assert_eq!(
        names(&select(
            3,
            &[repo("Payments")],
            &quiet,
            false,
            &[],
            &[payments]
        )),
        [repo("Payments")]
    );
}

#[test]
fn a_requested_hypothesis_the_repository_does_not_define_is_named() {
    let payments = specialist("Payments", &[], false);
    let asked = [
        Hypothesis::RaceCondition,
        Hypothesis::Repository("Payments".into()),
        Hypothesis::Repository("Ledger".into()),
    ];
    assert_eq!(undefined(&asked, &[payments]), ["Ledger"]);
    assert_eq!(undefined(&asked[..1], &[]), Vec::<&str>::new());
}

#[test]
fn a_repository_specialist_hunts_with_its_own_words_and_instruction() {
    let resolved = review::resolve(
        &review::Config::default(),
        &[],
        &review::builtins(),
        None,
        None,
        None,
    )
    .expect("standard");
    let payments = specialist("Payments", &[], false);
    let swarm = [
        Hypothesis::Correctness,
        Hypothesis::Repository("Payments".into()),
    ];
    let files = [
        file("src/charge.rs", "+charge(card);\n"),
        file("src/ui.rs", "+render();\n"),
    ];
    let agents = plan(&swarm, &files, &[payments]).agents;
    assert_eq!(agents[1].slice_paths, ["src/charge.rs"]);
    assert_eq!(agents[1].extra_instructions, "Hunt Payments.");
    let text = prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice.md".as_ref(),
        &agents[1],
        "n0nce",
        &swarm,
    );
    assert!(text.contains(
        "## Your hypothesis: Payments\n\nHunt Payments.\n\nThis repository defines this hypothesis"
    ));
    assert!(text.contains("\"hypothesis\":\"Payments\""));
    assert!(text.contains("the Correctness reviewer covers everything else and the rules"));
    let builtin = prompt(
        &resolved,
        "/p/pack.md".as_ref(),
        "/p/slice.md".as_ref(),
        &agents[0],
        "n0nce",
        &swarm,
    );
    assert!(!builtin.contains("This repository defines this hypothesis"));
}

#[test]
fn a_repository_specialist_keeps_its_findings_under_its_own_name() {
    let payments = Hypothesis::Repository("Payments".into());
    let consolidated = consolidate(
        vec![(
            payments.clone(),
            validated(vec![finding("a", Severity::P1, None)]),
        )],
        10,
    )
    .expect("answered");
    assert_eq!(consolidated.findings[0].hypothesis, Some(payments.clone()));
    assert_eq!(consolidated.covered, [payments]);
}

#[test]
fn one_word_a_change_repeats_does_not_choose_a_specialist() {
    use Hypothesis as H;
    let crud = [file(
        "src/blacklist/blacklist.controller.ts",
        &added(&[
            "async create(dto: CreateBlacklistEntryDto) {",
            "return this.service.create(dto);",
            "const entry = await this.dao.create(data);",
            "fs.writeFileSync(out, body);",
            "const theme = tokens.primary;",
            "const spacing = tokens.space;",
        ]),
    )];
    assert_eq!(
        names(&select(3, &[], &crud, false, &[], &[])),
        [H::Correctness, H::BrokenContract, H::CrossLayerMismatch],
        "`create` and `write` are any CRUD change's words, and `token` alone is not a credential"
    );
    let auth = [file(
        "src/admin/guard.ts",
        &added(&[
            "if (!user.permissions.includes(\"admin\")) {",
            "const token = req.headers.authorization;",
        ]),
    )];
    assert_eq!(
        names(&select(2, &[], &auth, false, &[], &[])),
        [H::Correctness, H::AuthBypass]
    );
}

#[test]
fn the_approved_specs_risks_are_reviewed_before_what_the_diff_words_suggest() {
    use Hypothesis as H;
    let credentials = [file(
        "docs/cors.md",
        &added(&["credentials and authorization tokens", "credentials again"]),
    )];
    let chosen = select(
        4,
        &[],
        &credentials,
        true,
        &[H::MissingValidation, H::Correctness],
        &[],
    );
    assert_eq!(
        names(&chosen),
        [
            H::IntentGap,
            H::Correctness,
            H::MissingValidation,
            H::AuthBypass
        ],
        "a risk already chosen is not chosen twice"
    );
    assert_eq!(chosen[2].reason, HypothesisChoice::SPEC_RISK);
}

#[test]
fn router_preserves_reserved_reviewers_and_prioritizes_included_files() {
    let files = [
        file("job.rs", "-send_once();"),
        file("webhook.rs", "+retry();"),
    ];
    let specialists = [
        specialist("Invoices", &["invoice"], true),
        specialist("Delivery", &["delivery"], false),
    ];
    let baseline = select(
        6,
        &[],
        &files,
        true,
        &[Hypothesis::AuthBypass],
        &specialists,
    );
    let request = router::Request::new(&baseline, &files, &specialists).unwrap();
    let intent = review::Intent {
        text: "Retry lost acknowledgements".into(),
        ..Default::default()
    };
    let prompt = request.prompt(Some(&intent), &[]);
    assert!(prompt.contains("Retry lost acknowledgements") && prompt.contains("-send_once()"));
    let answer =
        r#"{"hypotheses":[{"name":"Idempotency","files":[0],"reason":"lost acknowledgement"}]}"#;
    let routed = request.parse(answer).unwrap();
    assert_eq!(routed.choices[..4], baseline[..4]);
    assert_eq!(routed.choices[4].hypothesis, Hypothesis::Idempotency);
    assert_eq!(routed.choices[5], baseline[4]);
    let mut plan = plan(&names(&routed.choices), &files, &specialists);
    routed.focus(&mut plan);
    assert_eq!(plan.agents[4].slice_paths, ["job.rs", "webhook.rs"]);
    assert!(request
        .parse(&answer.replace("Idempotency", "Delivery"))
        .is_some());
    for name in [
        "Unknown",
        "IntentGap",
        "Correctness",
        "AuthBypass",
        "Invoices",
    ] {
        assert!(request
            .parse(&answer.replace("Idempotency", name))
            .is_none());
    }
    assert!(request.parse(&answer.replace("[0]", "[2]")).is_none());
    assert!(request.parse("not json").is_none());
    assert!(router::Request::new(&baseline[..4], &files, &specialists).is_none());
    let explicit = select(3, &[Hypothesis::DeadCode], &files, false, &[], &[]);
    assert!(router::Request::new(&explicit, &files, &[]).is_none());
}

#[test]
fn specialist_risks_can_win_the_only_open_seat_without_a_model() {
    for (path, patch, expected) in [
        (
            "events/webhook.rs",
            "+dedup(delivery)",
            Hypothesis::Idempotency,
        ),
        ("settings.toml", "+[config]", Hypothesis::ConfigDrift),
        ("queue.rs", "+unbounded()", Hypothesis::UnboundedGrowth),
        (
            "db/query.rs",
            "+select * from posts",
            Hypothesis::NPlusOneQuery,
        ),
    ] {
        let choices = select(3, &[], &[file(path, patch)], true, &[], &[]);
        assert_eq!(choices[2].hypothesis, expected);
    }
}

#[test]
fn a_change_to_money_brings_in_the_money_flow_reviewer() {
    let files = [file(
        "src/billing/refund.rs",
        &added(&[
            "let refund_amount = payment.amount - fee;",
            "ledger.debit(account, refund_amount);",
            "balance -= refund_amount;",
        ]),
    )];
    let chosen = select(3, &[], &files, false, &[], &[]);
    assert!(
        names(&chosen).contains(&Hypothesis::MoneyFlow),
        "{chosen:?}"
    );
}
