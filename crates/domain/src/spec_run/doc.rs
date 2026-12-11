//! What an ADR or a technical doc of a draft-only run must declare in its `forge.doc/v1` block
//! and its sections, and the warnings G1 shows beside it. A draft-only spec is checked by
//! [`super::draft::check_spec`] instead.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::draft::{command_program, hedges_in, Rating};
use super::model::{CriteriaDiff, DocKind};
use super::schema::{find_block, MAX_SPEC_BYTES};

pub const DOC_SCHEMA: &str = "forge.doc/v1";
/// A doc past this is skimmed rather than read; a warning, never a refusal.
pub const LONG_DOC_BYTES: usize = 24 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdrStatus {
    Proposed,
    Accepted,
    Superseded,
}

impl AdrStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Accepted => "accepted",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocOption {
    pub name: String,
    /// Why it lost; empty only for the chosen option.
    #[serde(default)]
    pub set_aside: Option<String>,
}

/// How a decision is held: the command that fails when it is broken, or why nothing can.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enforcement {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub not_enforced: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocBlock {
    pub kind: DocKind,
    /// Required for an ADR.
    #[serde(default)]
    pub status: Option<AdrStatus>,
    /// The decision sets a rule or convention, so the doc shows a good and a bad example.
    #[serde(default)]
    pub sets_rule: bool,
    pub readiness: BTreeMap<String, Rating>,
    pub options: Vec<DocOption>,
    pub chosen: String,
    /// Required for an ADR.
    #[serde(default)]
    pub enforcement: Option<Enforcement>,
    #[serde(default)]
    pub supersedes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedDoc {
    pub block: DocBlock,
    pub warnings: Vec<String>,
    /// The enforcement command's program, for the checkout to confirm it exists.
    pub enforcement_program: Option<String>,
}

const ADR_READINESS: [&str; 6] = [
    "context",
    "options",
    "decision",
    "consequences",
    "enforcement",
    "terminology",
];
const TECH_DOC_READINESS: [&str; 7] = [
    "problem",
    "goals",
    "design",
    "contracts",
    "options",
    "risks",
    "terminology",
];

const ADR_SECTIONS: [&str; 7] = [
    "Context",
    "Options considered",
    "Decision",
    "Consequences",
    "Enforcement",
    "Assumptions",
    "Out of scope",
];
const TECH_DOC_SECTIONS: [&str; 8] = [
    "Problem",
    "Goals",
    "Design",
    "Contracts",
    "Options considered",
    "Risks",
    "Assumptions",
    "Out of scope",
];
const EXAMPLES: &str = "Examples";

/// The readiness categories a kind rates, in the order its prompt names them.
#[must_use]
pub fn readiness_categories(kind: DocKind) -> &'static [&'static str] {
    match kind {
        DocKind::Adr => &ADR_READINESS,
        _ => &TECH_DOC_READINESS,
    }
}

/// The `## ` sections a kind cannot leave out.
#[must_use]
pub fn required_sections(kind: DocKind) -> &'static [&'static str] {
    match kind {
        DocKind::Adr => &ADR_SECTIONS,
        _ => &TECH_DOC_SECTIONS,
    }
}

/// The `forge.doc/v1` block of a doc, for display; it was checked when the doc was saved.
#[must_use]
pub fn doc_block(text: &str) -> Option<DocBlock> {
    serde_json::from_value(find_block(text, DOC_SCHEMA)?).ok()
}

/// # Errors
/// Every reason the doc is refused: over the size cap, no title, no `forge.doc/v1` block or one of
/// another kind, a readiness category left out, unknown or rated Missing, fewer than two options or
/// a chosen one that is not among them, a required section missing, and for an ADR no status or
/// no enforcement.
pub fn check_doc(kind: DocKind, text: &str) -> Result<CheckedDoc, Vec<String>> {
    if kind == DocKind::Spec {
        return Err(vec!["a spec is checked as a spec".to_owned()]);
    }
    if text.len() > MAX_SPEC_BYTES {
        return Err(vec![format!("a doc is capped at {MAX_SPEC_BYTES} bytes")]);
    }
    let mut errors = Vec::new();
    if !text.lines().any(|line| line.starts_with("# ")) {
        errors.push("the doc has no `# ` title".to_owned());
    }
    let sections = sections(text);
    let has = |name: &str| section(&sections, name).is_some();
    errors.extend(
        required_sections(kind)
            .iter()
            .filter(|name| !has(name))
            .map(|name| format!("the doc has no `## {name}` section")),
    );
    let block = match block_of(text) {
        Ok(block) => block,
        Err(error) => {
            errors.push(error);
            return Err(errors);
        }
    };
    if block.kind != kind {
        errors.push(format!(
            "the block's kind is {}, but this run drafts {}",
            block.kind.as_str(),
            kind.as_str()
        ));
    }
    errors.extend(readiness_errors(kind, &block.readiness));
    errors.extend(option_errors(&block));
    if block.sets_rule && !has(EXAMPLES) {
        errors.push(format!(
            "a decision that sets a rule shows it under `## {EXAMPLES}`: one good case, one bad"
        ));
    }
    if kind == DocKind::Adr {
        if block.status.is_none() {
            errors.push("an ADR's block names its status: proposed, accepted or superseded".into());
        }
        errors.extend(enforcement_error(block.enforcement.as_ref()));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let warnings = warnings(text, &sections, &block);
    let enforcement_program = block
        .enforcement
        .as_ref()
        .and_then(|e| e.command.as_deref())
        .and_then(command_program)
        .map(str::to_owned);
    Ok(CheckedDoc {
        block,
        warnings,
        enforcement_program,
    })
}

fn block_of(text: &str) -> Result<DocBlock, String> {
    let value = find_block(text, DOC_SCHEMA).ok_or_else(|| {
        format!("the doc has no JSON block with \"schema\": \"{DOC_SCHEMA}\" (kind, readiness, options, chosen)")
    })?;
    serde_json::from_value(value).map_err(|e| format!("{DOC_SCHEMA}: {e}"))
}

fn readiness_errors(kind: DocKind, readiness: &BTreeMap<String, Rating>) -> Vec<String> {
    let expected = readiness_categories(kind);
    let mut errors: Vec<String> = expected
        .iter()
        .filter_map(|name| match readiness.get(*name) {
            None => Some(format!("readiness: {name} is left out")),
            Some(Rating::Missing) => Some(format!(
                "readiness: {name} is Missing; resolve it before saving"
            )),
            Some(_) => None,
        })
        .collect();
    errors.extend(
        readiness
            .keys()
            .filter(|key| !expected.contains(&key.as_str()))
            .map(|key| {
                format!(
                    "readiness: {key} is not a category; rate {}",
                    expected.join(", ")
                )
            }),
    );
    errors
}

fn option_errors(block: &DocBlock) -> Vec<String> {
    let mut errors = Vec::new();
    if block.options.len() < 2 {
        errors.push(
            "name at least two options, keeping what exists among them: one option is not a \
             decision"
                .to_owned(),
        );
    }
    let mut seen = Vec::new();
    for option in &block.options {
        let name = option.name.trim();
        if name.is_empty() {
            errors.push("an option has no name".to_owned());
        } else if seen.contains(&name) {
            errors.push(format!("option {name} appears twice"));
        } else {
            seen.push(name);
        }
    }
    if !seen.contains(&block.chosen.trim()) {
        errors.push(format!(
            "chosen ({}) is not one of the options",
            block.chosen.trim()
        ));
    }
    errors
}

fn enforcement_error(enforcement: Option<&Enforcement>) -> Option<String> {
    let filled = |s: &Option<String>| s.as_deref().is_some_and(|s| !s.trim().is_empty());
    let (command, not_enforced) = enforcement.map_or((false, false), |e| {
        (filled(&e.command), filled(&e.not_enforced))
    });
    match (command, not_enforced) {
        (true, false) | (false, true) => None,
        (true, true) => {
            Some("enforcement is a command or not_enforced with its reason, not both".to_owned())
        }
        (false, false) => Some(
            "enforcement names the command that fails when the decision is broken, or \
             not_enforced with why no check can hold it"
                .to_owned(),
        ),
    }
}

fn warnings(text: &str, sections: &[(String, String)], block: &DocBlock) -> Vec<String> {
    let mut warnings = Vec::new();
    let chosen = block.chosen.trim();
    for option in &block.options {
        let name = option.name.trim();
        let explained = option
            .set_aside
            .as_deref()
            .is_some_and(|why| !why.trim().is_empty());
        if name != chosen && !explained {
            warnings.push(format!("option {name} does not say why it was set aside"));
        }
    }
    if let Some(discussed) = section(sections, "Options considered") {
        let discussed = discussed.to_lowercase();
        for option in &block.options {
            let name = option.name.trim();
            if !discussed.contains(&name.to_lowercase()) {
                warnings.push(format!(
                    "option {name} is not discussed under Options considered"
                ));
            }
        }
    }
    if let Some(decision) = section(sections, "Decision") {
        let lower = decision.to_lowercase();
        let words: Vec<&str> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let found = hedges_in(&words);
        if !found.is_empty() {
            warnings.push(format!(
                "the decision hedges ({}): state what is decided",
                found.join(", ")
            ));
        }
    }
    if text.len() > LONG_DOC_BYTES {
        warnings.push(format!(
            "the doc is over {} KiB: cut what a reader does not need to decide",
            LONG_DOC_BYTES / 1024
        ));
    }
    warnings
}

/// `## ` sections outside code fences, as (heading, body); the heading keeps its spelling.
/// The `forge.doc/v1` fence belongs to no section, so a readiness change rewrites none.
fn sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut fence: Option<String> = None;
    for line in text.lines() {
        let marker = line.trim_start().starts_with("```");
        if let Some(mut block) = fence.take() {
            block.push_str(line);
            block.push('\n');
            if !marker {
                fence = Some(block);
            } else if !block.contains(DOC_SCHEMA) {
                if let Some((_, body)) = out.last_mut() {
                    body.push_str(&block);
                }
            }
            continue;
        }
        if marker {
            fence = Some(format!("{line}\n"));
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            out.push((heading.trim().to_owned(), String::new()));
            continue;
        }
        if line.starts_with("# ") {
            continue;
        }
        if let Some((_, body)) = out.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some(block) = fence.filter(|block| !block.contains(DOC_SCHEMA)) {
        if let Some((_, body)) = out.last_mut() {
            body.push_str(&block);
        }
    }
    out
}

fn section<'a>(sections: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let name = name.to_lowercase();
    sections
        .iter()
        .find(|(heading, _)| heading.to_lowercase().starts_with(&name))
        .map(|(_, body)| body.as_str())
}

/// The sections `new` adds, removes or rewrites against `old`, by heading.
#[must_use]
pub fn sections_diff(old: &str, new: &str) -> CriteriaDiff {
    let map = |text: &str| -> BTreeMap<String, String> {
        sections(text)
            .into_iter()
            .map(|(heading, body)| (heading, body.trim().to_owned()))
            .collect()
    };
    let (before, after) = (map(old), map(new));
    CriteriaDiff {
        added: after
            .keys()
            .filter(|k| !before.contains_key(*k))
            .cloned()
            .collect(),
        removed: before
            .keys()
            .filter(|k| !after.contains_key(*k))
            .cloned()
            .collect(),
        changed: after
            .iter()
            .filter(|(k, body)| before.get(*k).is_some_and(|old| old != *body))
            .map(|(k, _)| k.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADR: &str = r#"# ADR: cache the transcript scan

## Context
Every snapshot rescans 201 MB of transcripts (measured: crates/daemon/src/core.rs:10).

## Options considered
| Option | Cost | Set aside because |
|---|---|---|
| Keep the scan | 0 | every Cmd+T pays it |
| TTL cache | small | chosen |

## Decision
We cache the scan for 10 s, keyed on the scanned roots.

## Consequences
Snapshots stop scanning; a new transcript shows up within 10 s.

## Enforcement
`cargo test -p daemon cache_` fails when a snapshot scans twice.

## Examples
Good: the key fingerprints the roots. Bad: the key fingerprints the result.

## Assumptions
- The roots change only when a project is added (inferred).

## Out of scope
Watching the transcript directories.

```json
{"schema": "forge.doc/v1", "kind": "adr", "status": "proposed", "sets_rule": true,
 "readiness": {"context": "clear", "options": "clear", "decision": "clear",
               "consequences": "partial", "enforcement": "clear", "terminology": "clear"},
 "options": [{"name": "Keep the scan", "set_aside": "every Cmd+T pays it"},
             {"name": "TTL cache"}],
 "chosen": "TTL cache",
 "enforcement": {"command": "cargo test -p daemon cache_"}}
```
"#;

    #[test]
    fn a_complete_adr_passes_and_names_its_enforcement_program() {
        let checked = check_doc(DocKind::Adr, ADR).expect("valid");
        assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
        assert_eq!(checked.enforcement_program.as_deref(), Some("cargo"));
        assert_eq!(checked.block.status, Some(AdrStatus::Proposed));
        assert_eq!(doc_block(ADR), Some(checked.block));
    }

    #[test]
    fn one_option_a_foreign_chosen_and_a_missing_rating_are_refused_together() {
        let text = ADR
            .replace(
                r#"[{"name": "Keep the scan", "set_aside": "every Cmd+T pays it"},
             {"name": "TTL cache"}]"#,
                r#"[{"name": "TTL cache"}]"#,
            )
            .replace(r#""chosen": "TTL cache""#, r#""chosen": "LRU""#)
            .replace(r#""terminology": "clear""#, r#""terminology": "missing""#);
        let errors = check_doc(DocKind::Adr, &text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("at least two options")));
        assert!(errors.iter().any(|e| e.contains("chosen (LRU)")));
        assert!(errors.iter().any(|e| e.contains("terminology is Missing")));
    }

    #[test]
    fn an_adr_needs_enforcement_examples_for_a_rule_and_every_section() {
        let text = ADR
            .replace(
                r#""enforcement": {"command": "cargo test -p daemon cache_"}"#,
                r#""supersedes": []"#,
            )
            .replace("## Examples\n", "## Samples\n")
            .replace("## Consequences\n", "## Effects\n");
        let errors = check_doc(DocKind::Adr, &text).unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.contains("enforcement names the command")));
        assert!(errors.iter().any(|e| e.contains("## Examples")));
        assert!(errors.iter().any(|e| e.contains("no `## Consequences`")));
    }

    #[test]
    fn a_block_of_another_kind_or_an_unknown_category_is_refused() {
        let text = ADR.replace(r#""kind": "adr""#, r#""kind": "tech_doc""#);
        assert!(check_doc(DocKind::Adr, &text)
            .unwrap_err()
            .iter()
            .any(|e| e.contains("this run drafts adr")));
        let text = ADR.replace(r#""context": "clear""#, r#""scope": "clear""#);
        let errors = check_doc(DocKind::Adr, &text).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("context is left out")));
        assert!(errors.iter().any(|e| e.contains("scope is not a category")));
    }

    #[test]
    fn an_unexplained_option_an_undiscussed_one_and_a_hedge_are_warnings() {
        let text = ADR
            .replace(r#", "set_aside": "every Cmd+T pays it""#, "")
            .replace("| Keep the scan | 0 | every Cmd+T pays it |\n", "")
            .replace("We cache the scan", "We might cache the scan");
        let warnings = check_doc(DocKind::Adr, &text).expect("valid").warnings;
        assert!(warnings
            .iter()
            .any(|w| w.contains("Keep the scan does not say why")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("Keep the scan is not discussed")));
        assert!(warnings.iter().any(|w| w.contains("hedges (might)")));
    }

    #[test]
    fn a_heading_inside_a_code_fence_is_not_a_section() {
        let text = ADR.replace(
            "## Examples\nGood",
            "## Examples\n```md\n## Decision\n```\nGood",
        );
        let sections = sections(&text);
        assert_eq!(sections.iter().filter(|(h, _)| h == "Decision").count(), 1);
    }

    #[test]
    fn the_sections_diff_names_added_removed_and_rewritten_headings() {
        let new = ADR
            .replace("Watching the transcript directories.", "Watching anything.")
            .replace("## Examples\n", "## Related\n");
        let diff = sections_diff(ADR, &new);
        assert_eq!(diff.added, vec!["Related".to_owned()]);
        assert_eq!(diff.removed, vec!["Examples".to_owned()]);
        assert_eq!(diff.changed, vec!["Out of scope".to_owned()]);
        assert!(sections_diff(ADR, ADR).is_empty());
    }

    #[test]
    fn a_readiness_change_rewrites_no_section_but_a_fence_in_a_section_still_counts() {
        let rerated = ADR.replace(r#""consequences": "partial""#, r#""consequences": "clear""#);
        assert!(sections_diff(ADR, &rerated).is_empty());

        let with_example = ADR.replace(
            "## Assumptions",
            "```json\n{\"ttl\": 10}\n```\n\n## Assumptions",
        );
        let rewritten = with_example.replace("{\"ttl\": 10}", "{\"ttl\": 30}");
        assert_eq!(
            sections_diff(&with_example, &rewritten).changed,
            vec!["Examples".to_owned()]
        );
    }

    #[test]
    fn a_tech_doc_rates_its_own_categories_and_needs_no_status() {
        let text = format!(
            "# Loader cache\n\n{}\n```json\n{}\n```\n",
            TECH_DOC_SECTIONS
                .iter()
                .map(|s| format!("## {s}\nKeep the scan or TTL cache.\n"))
                .collect::<String>(),
            r#"{"schema": "forge.doc/v1", "kind": "tech_doc",
 "readiness": {"problem": "clear", "goals": "clear", "design": "clear", "contracts": "clear",
               "options": "clear", "risks": "partial", "terminology": "clear"},
 "options": [{"name": "Keep the scan", "set_aside": "slow"}, {"name": "TTL cache"}],
 "chosen": "TTL cache"}"#
        );
        let checked = check_doc(DocKind::TechDoc, &text).expect("valid");
        assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
        assert_eq!(checked.enforcement_program, None);
    }
}
