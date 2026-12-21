use std::collections::{HashMap, HashSet};

use domain::{Finding, Lineage, ReviewRun, ReviewTarget};

/// Same workspace and preset, then the same branch for a workspace run or the
/// same pull request for a pull-request run.
#[must_use]
pub fn same_lineage(a: &ReviewRun, b: &ReviewRun) -> bool {
    if a.workspace_id != b.workspace_id || a.preset != b.preset {
        return false;
    }
    match (&a.target, &b.target) {
        (ReviewTarget::Workspace { .. }, ReviewTarget::Workspace { .. }) => a.branch == b.branch,
        (
            ReviewTarget::PullRequest { number: a, .. },
            ReviewTarget::PullRequest { number: b, .. },
        ) => a == b,
        _ => false,
    }
}

pub fn mark_lineage(current: &mut [Finding], previous: &[Finding]) {
    let before: HashSet<&str> = previous.iter().map(|f| f.fingerprint.as_str()).collect();
    for finding in current {
        finding.lineage = if before.contains(finding.fingerprint.as_str()) {
            Lineage::Persisting
        } else {
            Lineage::New
        };
    }
}

/// The previous run's findings that the current run no longer reports. A dismissed
/// one is left out, and so is one in `withheld`: the reviewer still reported it
/// and validation hid it, which is not a fix either.
#[must_use]
pub fn resolved(previous: &[Finding], current: &[Finding], withheld: &[String]) -> Vec<Finding> {
    let now: HashSet<&str> = current
        .iter()
        .map(|f| f.fingerprint.as_str())
        .chain(withheld.iter().map(String::as_str))
        .collect();
    previous
        .iter()
        .filter(|f| f.is_standing() && !now.contains(f.fingerprint.as_str()))
        .cloned()
        .collect()
}

/// Lines a change may move around a reported line and still count as touching it.
const LATE_SLACK: u32 = 3;

/// `New` findings on a line the previous run reviewed and nothing changed since:
/// that run could have reported them and did not. `reviewed_before` is the
/// previous run's included paths; `changed` is `git_service::changed_lines`' new-side ranges
/// between the two reviewed trees, per path.
#[must_use]
pub fn late(
    current: &[Finding],
    reviewed_before: &[String],
    changed: &HashMap<String, Vec<(u32, u32)>>,
) -> u32 {
    let reviewed: HashSet<&str> = reviewed_before.iter().map(String::as_str).collect();
    let count = current
        .iter()
        .filter(|finding| {
            finding.lineage == Lineage::New && reviewed.contains(finding.path.as_str())
        })
        .filter(|finding| {
            finding.line.is_some_and(|line| {
                !changed.get(&finding.path).is_some_and(|ranges| {
                    ranges.iter().any(|(first, last)| {
                        line + LATE_SLACK >= *first && line <= last + LATE_SLACK
                    })
                })
            })
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}
