use std::collections::HashSet;
use std::fmt::Write as _;

use crate::clip;
use crate::pack::{neutralise, redact};

/// Bytes of the pack's `<intent>` block, after redaction and escaping.
pub const MAX_INTENT_BYTES: usize = 8 * 1024;

/// Bytes of one source read before it is cleaned, so an oversized description
/// costs the redaction no more than a block's worth of text.
const MAX_SOURCE_BYTES: usize = 2 * MAX_INTENT_BYTES;

const TRAILERS: [&str; 11] = [
    "co-authored-by",
    "signed-off-by",
    "reviewed-by",
    "acked-by",
    "tested-by",
    "reported-by",
    "suggested-by",
    "helped-by",
    "cc",
    "change-id",
    "generated-by",
];

const SQUASHED: [&str; 3] = ["fixup!", "squash!", "amend!"];

/// One commit of the reviewed range, as its author wrote it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitMessage {
    pub subject: String,
    pub body: String,
    /// The body reached here already cut.
    pub body_truncated: bool,
}

/// What the change says it is meant to do, ready for the pack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Intent {
    /// Redacted and escaped, at most [`MAX_INTENT_BYTES`].
    pub text: String,
    /// Such as `pull request title` or `3 commit message(s)`.
    pub sources: Vec<String>,
    /// A source or the block was cut; a caller that read a source already
    /// cut upstream sets it too.
    pub truncated: bool,
    pub redactions: u32,
}

/// [`build_with_spec`] without a spec.
#[must_use]
pub fn build(
    title: Option<&str>,
    description: Option<&str>,
    commits: &[CommitMessage],
) -> Option<Intent> {
    build_with_spec(None, title, description, commits)
}

/// The change's stated intent: the sections of the `spec` a person approved for it (see
/// [`spec_sections`]), its pull request's `title` and `description`, and the messages of its
/// non-merge `commits`, oldest first.
///
/// Trailers, `fixup!`/`squash!`/`amend!` commits and repeated messages are
/// left out. Only sources a person stated or approved belong here: never
/// the implementing agent's transcript or the prompts it was sent. `None` when nothing is stated.
#[must_use]
pub fn build_with_spec(
    spec: Option<&str>,
    title: Option<&str>,
    description: Option<&str>,
    commits: &[CommitMessage],
) -> Option<Intent> {
    let mut sources = Vec::new();
    let mut truncated = false;
    let mut raw = String::new();
    if let Some(spec) = spec.and_then(spec_sections) {
        let _ = writeln!(
            raw,
            "Approved spec, the criteria first:\n{}\n",
            source(&spec, &mut truncated)
        );
        sources.push("approved spec".to_owned());
    }
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    if let Some(title) = title {
        let _ = writeln!(
            raw,
            "Pull request title: {}\n",
            source(title, &mut truncated)
        );
        sources.push("pull request title".to_owned());
    }
    if let Some(description) = description.map(str::trim).filter(|text| !text.is_empty()) {
        let _ = writeln!(
            raw,
            "Pull request description:\n{}\n",
            source(description, &mut truncated)
        );
        sources.push("pull request description".to_owned());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut listed = String::new();
    let mut count = 0usize;
    for commit in commits {
        let subject = source(&commit.subject, &mut truncated).trim_start();
        if subject.is_empty() || SQUASHED.iter().any(|prefix| subject.starts_with(prefix)) {
            continue;
        }
        let body = without_trailers(source(&commit.body, &mut truncated));
        if (body.is_empty() && title == Some(subject)) || !seen.insert(format!("{subject}\n{body}"))
        {
            continue;
        }
        truncated |= commit.body_truncated;
        let _ = writeln!(listed, "- {subject}");
        for line in body.lines() {
            if line.is_empty() {
                listed.push('\n');
            } else {
                let _ = writeln!(listed, "  {line}");
            }
        }
        count += 1;
    }
    if count > 0 {
        let _ = write!(raw, "Commit messages, oldest first:\n{listed}");
        sources.push(format!("{count} commit message(s)"));
    }
    if sources.is_empty() {
        return None;
    }
    let (redacted, redactions) = redact(&raw);
    let escaped = neutralise(&redacted);
    let text = on_a_line(escaped.trim_end(), MAX_INTENT_BYTES);
    truncated |= text.len() < escaped.trim_end().len();
    Some(Intent {
        text: text.to_owned(),
        sources,
        truncated,
        redactions,
    })
}

#[must_use]
pub fn attach(previous: Option<Intent>, label: &str, document: &str) -> Intent {
    let mut intent = previous.unwrap_or_default();
    let (text, redactions) = redact(&format!("Selected reference ({label}):\n{document}"));
    let combined = format!("{}\n\n{}", neutralise(&text), intent.text);
    let kept = on_a_line(&combined, MAX_INTENT_BYTES);
    intent.truncated |= kept.len() < combined.len();
    intent.text = kept.to_owned();
    intent.sources.insert(0, redact(label).0);
    intent.redactions += redactions;
    intent
}

fn source<'a>(text: &'a str, truncated: &mut bool) -> &'a str {
    let kept = clip(text, MAX_SOURCE_BYTES);
    *truncated |= kept.len() < text.len();
    kept.trim_end()
}

fn without_trailers(body: &str) -> String {
    let kept: Vec<&str> = body.lines().filter(|line| !trailer(line)).collect();
    kept.join("\n").trim().to_owned()
}

fn trailer(line: &str) -> bool {
    line.trim_start()
        .split_once(':')
        .is_some_and(|(key, _)| TRAILERS.iter().any(|t| key.trim().eq_ignore_ascii_case(t)))
}

/// The longest prefix of `text` within `max` bytes that ends on a line, or
/// on a char when its first line alone is longer.
fn on_a_line(text: &str, max: usize) -> &str {
    let prefix = clip(text, max);
    if prefix.len() == text.len() || text.as_bytes().get(prefix.len()) == Some(&b'\n') {
        return prefix;
    }
    match prefix.rfind('\n') {
        Some(end) if end > 0 => prefix[..end].trim_end(),
        _ => prefix,
    }
}

/// The sections of an approved spec a reviewer judges the change against, in this order.
const SPEC_SECTIONS: [&str; 4] = [
    "acceptance criteria",
    "boundaries",
    "unchanged behaviour",
    "assumptions",
];

/// The [`SPEC_SECTIONS`] of `prose` (a spec without its JSON block), each with its heading, the
/// acceptance criteria first; `None` when it has none of them. `## Out of scope` travels as the
/// acknowledged scope instead.
#[must_use]
pub fn spec_sections(prose: &str) -> Option<String> {
    let lines: Vec<&str> = prose.lines().collect();
    let heading = |line: &str| {
        let hashes = line.bytes().take_while(|b| *b == b'#').count();
        ((1..=6).contains(&hashes) && line[hashes..].starts_with(' '))
            .then(|| (hashes, line[hashes..].trim().to_ascii_lowercase()))
    };
    let mut out = String::new();
    for wanted in SPEC_SECTIONS {
        let Some(start) = lines
            .iter()
            .position(|line| heading(line).is_some_and(|(_, title)| title.starts_with(wanted)))
        else {
            continue;
        };
        let level = heading(lines[start]).map_or(0, |(level, _)| level);
        let end = lines[start + 1..]
            .iter()
            .position(|line| heading(line).is_some_and(|(next, _)| next <= level))
            .map_or(lines.len(), |at| start + 1 + at);
        let section = lines[start..end].join("\n");
        let _ = writeln!(out, "{}\n", section.trim_end());
    }
    let out = out.trim_end();
    (!out.is_empty()).then(|| out.to_owned())
}
