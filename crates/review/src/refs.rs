//! Tickets and documents a change's description or commits point at.

use std::collections::HashSet;

/// Issues Forge reads with `gh` for one run.
pub const MAX_LINKED_ISSUES: usize = 5;
/// Links the reviewer is told about but Forge does not read.
pub const MAX_REFERENCES: usize = 10;
/// Bytes of one linked issue kept in the pack.
pub const MAX_LINKED_ISSUE_BYTES: usize = 4 * 1024;

const CLOSING: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// Upper-case prefixes that look like a ticket key and are not one.
const NOT_TICKETS: [&str; 12] = [
    "UTF", "SHA", "ISO", "RFC", "ADR", "TLS", "HTTP", "AES", "RSA", "IPV", "ARM", "GPT",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct References {
    /// `#123` or an issue URL, as `gh issue view` takes it; closing keywords first.
    pub issues: Vec<String>,
    /// Other links and ticket keys, such as a Jira key, a Linear or artifact URL.
    pub others: Vec<String>,
}

/// The references in `texts`, deduplicated, at most [`MAX_LINKED_ISSUES`] issues and
/// [`MAX_REFERENCES`] others; how many were past either cap is the second value.
#[must_use]
pub fn references(texts: &[&str]) -> (References, usize) {
    let mut closing = Vec::new();
    let mut mentioned = Vec::new();
    let mut others = Vec::new();
    let mut seen = HashSet::new();
    for text in texts {
        let words: Vec<&str> = text.split_whitespace().collect();
        for (at, raw) in words.iter().enumerate() {
            let word = raw.trim_matches(|c: char| "()[]{}<>\"'`,.;:!?".contains(c));
            let after_closing = at > 0
                && CLOSING.contains(
                    &words[at - 1]
                        .trim_end_matches(':')
                        .to_ascii_lowercase()
                        .as_str(),
                );
            if let Some(issue) = issue_ref(word) {
                if seen.insert(issue.clone()) {
                    if after_closing {
                        closing.push(issue);
                    } else {
                        mentioned.push(issue);
                    }
                }
            } else if let Some(other) = other_ref(word) {
                if seen.insert(other.clone()) {
                    others.push(other);
                }
            }
        }
    }
    let mut issues = closing;
    issues.extend(mentioned);
    let past = issues.len().saturating_sub(MAX_LINKED_ISSUES)
        + others.len().saturating_sub(MAX_REFERENCES);
    issues.truncate(MAX_LINKED_ISSUES);
    others.truncate(MAX_REFERENCES);
    (References { issues, others }, past)
}

fn issue_ref(word: &str) -> Option<String> {
    if let Some(number) = word.strip_prefix('#') {
        return (!number.is_empty()
            && number.len() <= 9
            && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| word.to_owned());
    }
    let rest = word.strip_prefix("https://")?;
    let mut parts = rest.split('/');
    let (_host, _owner, _repo, kind, number) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    (kind == "issues"
        && parts.next().is_none()
        && number.bytes().all(|b| b.is_ascii_digit())
        && !number.is_empty())
    .then(|| word.to_owned())
}

fn other_ref(word: &str) -> Option<String> {
    if word.starts_with("https://") || word.starts_with("http://") {
        let lower = word.to_ascii_lowercase();
        let image = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg"]
            .iter()
            .any(|ext| lower.ends_with(ext));
        return (!image && word.len() <= 512).then(|| word.to_owned());
    }
    let (key, number) = word.split_once('-')?;
    let ticket = (2..=10).contains(&key.len())
        && key.starts_with(|c: char| c.is_ascii_uppercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && (1..=7).contains(&number.len())
        && number.bytes().all(|b| b.is_ascii_digit())
        && !NOT_TICKETS.contains(&key);
    ticket.then(|| word.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_issues_come_first_and_other_links_are_listed() {
        let (refs, past) = references(&[
            "See #3 and PAY-412 for the rounding rule.",
            "Fixes #12. Spec: https://acme.atlassian.net/browse/PAY-412 \
             https://claude.ai/artifact/abc (diagram https://x.io/a.png)",
            "Closes https://github.com/acme/pay/issues/7, UTF-8 safe, see ADR-012",
        ]);
        assert_eq!(
            refs.issues,
            ["#12", "https://github.com/acme/pay/issues/7", "#3"]
        );
        assert_eq!(
            refs.others,
            [
                "PAY-412",
                "https://acme.atlassian.net/browse/PAY-412",
                "https://claude.ai/artifact/abc"
            ]
        );
        assert_eq!(past, 0);
    }

    #[test]
    fn caps_are_reported_not_silent() {
        let text: Vec<String> = (1..=8).map(|n| format!("#{n}")).collect();
        let (refs, past) = references(&[&text.join(" ")]);
        assert_eq!(refs.issues.len(), MAX_LINKED_ISSUES);
        assert_eq!(past, 3);
    }
}
