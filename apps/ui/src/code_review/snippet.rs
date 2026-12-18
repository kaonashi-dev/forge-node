use domain::Finding;
use rune_kit::diff::{FileDiff, LineKind};
use std::collections::HashMap;

pub struct SnippetLine {
    pub number: u32,
    pub text: String,
    pub kind: LineKind,
}
const SNIPPET_RADIUS: u32 = 2;
pub fn snippet(file: &FileDiff, line: u32, radius: u32) -> Option<Vec<SnippetLine>> {
    file.new_path.as_ref()?;
    let hunk = file
        .hunks
        .iter()
        .find(|h| h.lines.iter().any(|l| l.new == Some(line)))?;
    let range = line.saturating_sub(radius)..=line.saturating_add(radius);
    Some(
        hunk.lines
            .iter()
            .filter_map(|l| {
                let number = l.new.filter(|n| range.contains(n))?;
                Some(SnippetLine {
                    number,
                    text: l.text.clone(),
                    kind: l.kind,
                })
            })
            .collect(),
    )
}
pub fn snippets(
    findings: &[Finding],
    files: &[FileDiff],
    paths: &[&str],
) -> HashMap<u32, Vec<SnippetLine>> {
    let by_path: HashMap<_, _> = paths.iter().copied().zip(files).rev().collect();
    findings
        .iter()
        .filter_map(|f| {
            let file = by_path.get(f.path.as_str())?;
            Some((f.id, snippet(file, f.line?, SNIPPET_RADIUS)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::finding;
    use super::*;
    fn file() -> FileDiff {
        rune_kit::diff::parse("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,4 +1,4 @@\n one\n-old\n+two\n three\n four\n@@ -6 +6 @@\n six\n").remove(0)
    }
    fn numbers(at: u32) -> Vec<u32> {
        snippet(&file(), at, 2)
            .unwrap()
            .into_iter()
            .map(|l| l.number)
            .collect()
    }
    #[test]
    fn a_line_at_a_hunks_start() {
        assert_eq!(numbers(1), [1, 2, 3]);
    }
    #[test]
    fn a_line_at_a_hunks_end() {
        assert_eq!(numbers(4), [2, 3, 4]);
    }
    #[test]
    fn a_line_outside_every_hunk_is_none() {
        assert!(snippet(&file(), 5, 2).is_none());
    }
    #[test]
    fn a_deleted_file_is_none() {
        let mut f = file();
        f.new_path = None;
        assert!(snippet(&f, 1, 2).is_none());
    }
    #[test]
    fn a_finding_without_a_line_has_no_entry() {
        assert!(
            snippets(
                &[finding(1, "a", None, domain::Severity::P1)],
                &[file()],
                &["a"]
            )
            .is_empty()
        );
    }
}
