//! Merging a pull request from Forge: what the host is asked to do, and the
//! squash message drafted from the pull request before a person edits it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Longest subject a merge request carries; GitHub truncates past this anyway.
pub const MAX_MERGE_SUBJECT_BYTES: usize = 256;
/// Longest message body a merge request carries.
pub const MAX_MERGE_BODY_BYTES: usize = 16 * 1024;
/// Bullets a drafted body lists before it counts the rest.
pub const SUMMARY_BULLETS: usize = 5;

const CO_AUTHOR_KEY: &str = "co-authored-by:";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MergeMethod {
    #[default]
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    /// A rebase replays the commits as they are, so it carries no message.
    #[must_use]
    pub const fn takes_message(self) -> bool {
        !matches!(self, Self::Rebase)
    }
}

/// How many `Co-authored-by` trailers a drafted message keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoAuthors {
    /// The one credited most often, so a pull request built over many
    /// sessions does not end in a column of identical trailers.
    #[default]
    One,
    All,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeAuthor {
    pub name: String,
    pub email: String,
    pub login: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCommit {
    pub headline: String,
    pub body: String,
    pub authors: Vec<MergeAuthor>,
}

/// What a merge message is drafted from, read from the host when the merge
/// dialog opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeContext {
    pub title: String,
    pub body: String,
    /// The pull request's author login.
    pub author: String,
    /// The head the message was drafted against; the merge is refused if it moved.
    pub head_oid: String,
    pub commits: Vec<MergeCommit>,
    /// Commits on the pull request; more than `commits.len()` when the read was capped.
    pub commits_total: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeMessage {
    pub subject: String,
    pub body: String,
}

/// `Title (#N)`, the pull request's summary bullets (or its commits'), and
/// the co-author trailers `co_authors` keeps.
#[must_use]
pub fn compose_merge_message(
    number: u32,
    context: &MergeContext,
    co_authors: CoAuthors,
) -> MergeMessage {
    let suffix = format!("(#{number})");
    let title = context.title.trim();
    let subject = if title.ends_with(&suffix) {
        title.to_owned()
    } else {
        format!("{title} {suffix}")
    };

    let mut bullets = summary_bullets(&context.body);
    let mut more = bullets.len().saturating_sub(SUMMARY_BULLETS);
    if bullets.is_empty() {
        bullets = commit_bullets(&context.commits);
        more = bullets.len().saturating_sub(SUMMARY_BULLETS) + context.commits_total as usize
            - context.commits.len().min(context.commits_total as usize);
    }
    bullets.truncate(SUMMARY_BULLETS);
    let mut lines: Vec<String> = bullets
        .into_iter()
        .map(|line| format!("- {line}"))
        .collect();
    if more > 0 {
        lines.push(format!("- and {more} more"));
    }

    let trailers: Vec<String> = credited(context)
        .into_iter()
        .take(match co_authors {
            CoAuthors::One => 1,
            CoAuthors::All => usize::MAX,
            CoAuthors::None => 0,
        })
        .map(|author| format!("Co-authored-by: {} <{}>", author.name, author.email))
        .collect();

    let mut body = lines.join("\n");
    if !trailers.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&trailers.join("\n"));
    }
    MergeMessage { subject, body }
}

/// The top-level items of the body's first list, preferring one under a
/// "Summary" heading; continuation lines join their item.
fn summary_bullets(body: &str) -> Vec<String> {
    let lines: Vec<&str> = body.lines().collect();
    let summary = lines.iter().position(|line| {
        let line = line.trim_start();
        line.starts_with('#')
            && line
                .trim_start_matches('#')
                .trim()
                .eq_ignore_ascii_case("summary")
    });
    let start = summary.map_or(0, |at| at + 1);
    let mut items: Vec<String> = Vec::new();
    let mut in_list = false;
    for line in &lines[start..] {
        if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            in_list = true;
            items.push(item.trim().to_owned());
        } else if in_list && line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            let trimmed = line.trim();
            if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
                continue;
            }
            if let Some(last) = items.last_mut() {
                last.push(' ');
                last.push_str(trimmed);
            }
        } else if in_list || (summary.is_some() && line.trim_start().starts_with('#')) {
            break;
        }
    }
    items.retain(|item| !item.is_empty());
    items
}

fn commit_bullets(commits: &[MergeCommit]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    commits
        .iter()
        .map(|commit| commit.headline.trim())
        .filter(|headline| {
            !headline.is_empty()
                && !headline.starts_with("Merge ")
                && !headline.starts_with("fixup!")
                && !headline.starts_with("squash!")
        })
        .filter(|headline| seen.insert(headline.to_ascii_lowercase()))
        .map(str::to_owned)
        .collect()
}

/// Everyone a commit credits besides the pull request's author, most credited first.
fn credited(context: &MergeContext) -> Vec<MergeAuthor> {
    let mut order: Vec<MergeAuthor> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut credit = |author: MergeAuthor| {
        let key = author.email.to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        let count = counts.entry(key.clone()).or_insert(0);
        if *count == 0 {
            order.push(author);
        }
        *count += 1;
    };
    for commit in &context.commits {
        for author in &commit.authors {
            let own = author
                .login
                .as_deref()
                .is_some_and(|login| login.eq_ignore_ascii_case(&context.author));
            if !own {
                credit(author.clone());
            }
        }
        for line in commit.body.lines() {
            if let Some(author) = co_author_trailer(line) {
                credit(author);
            }
        }
    }
    let rank = |author: &MergeAuthor| counts[&author.email.to_ascii_lowercase()];
    order.sort_by_key(|author| std::cmp::Reverse(rank(author)));
    order
}

fn co_author_trailer(line: &str) -> Option<MergeAuthor> {
    let line = line.trim();
    let key = line.get(..CO_AUTHOR_KEY.len())?;
    if !key.eq_ignore_ascii_case(CO_AUTHOR_KEY) {
        return None;
    }
    let value = line[CO_AUTHOR_KEY.len()..].trim();
    let (name, rest) = value.split_once('<')?;
    let email = rest.strip_suffix('>')?.trim();
    (!email.is_empty()).then(|| MergeAuthor {
        name: name.trim().to_owned(),
        email: email.to_owned(),
        login: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(headline: &str, body: &str) -> MergeCommit {
        MergeCommit {
            headline: headline.into(),
            body: body.into(),
            authors: vec![MergeAuthor {
                name: "Sam".into(),
                email: "sam@example.com".into(),
                login: Some("sam".into()),
            }],
        }
    }

    fn context(body: &str, commits: Vec<MergeCommit>) -> MergeContext {
        let commits_total = u32::try_from(commits.len()).unwrap();
        MergeContext {
            title: "Lay out Settings as cards".into(),
            body: body.into(),
            author: "sam".into(),
            head_oid: "a".repeat(40),
            commits,
            commits_total,
        }
    }

    const CLAUDE: &str = "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>";

    #[test]
    fn a_squash_keeps_one_co_author_however_many_commits_repeat_it() {
        let ctx = context(
            "## Summary\n- Cards for every page\n- A clustered nav\n  across three groups\n\n## Test plan\n- [x] gate",
            vec![
                commit("One", &format!("Why.\n\n{CLAUDE}")),
                commit("Two", &format!("{CLAUDE}\nCo-authored-by: Ana <ana@example.com>")),
                commit("Three", CLAUDE),
            ],
        );
        let message = compose_merge_message(109, &ctx, CoAuthors::One);
        assert_eq!(message.subject, "Lay out Settings as cards (#109)");
        assert_eq!(
            message.body,
            "- Cards for every page\n- A clustered nav across three groups\n\n\
             Co-authored-by: Claude Opus 5.5 <noreply@anthropic.com>"
        );
        let all = compose_merge_message(109, &ctx, CoAuthors::All);
        assert!(all.body.ends_with(
            "Co-authored-by: Claude Opus 5.5 <noreply@anthropic.com>\n\
             Co-authored-by: Ana <ana@example.com>"
        ));
        let none = compose_merge_message(109, &ctx, CoAuthors::None);
        assert!(!none.body.contains("Co-authored-by"));
    }

    #[test]
    fn without_a_summary_list_the_commits_become_the_bullets_and_the_rest_is_counted() {
        let commits = (1..=7)
            .map(|at| commit(&format!("Step {at}"), ""))
            .chain([commit("Merge branch 'main'", ""), commit("Step 1", "")])
            .collect();
        let mut ctx = context("Plain prose.", commits);
        ctx.commits_total = 12;
        let message = compose_merge_message(4, &ctx, CoAuthors::One);
        assert_eq!(
            message.body,
            "- Step 1\n- Step 2\n- Step 3\n- Step 4\n- Step 5\n- and 5 more"
        );
    }

    #[test]
    fn a_title_that_already_names_its_number_is_not_suffixed_twice() {
        let mut ctx = context("", Vec::new());
        ctx.title = "Ship it (#7)".into();
        assert_eq!(
            compose_merge_message(7, &ctx, CoAuthors::One).subject,
            "Ship it (#7)"
        );
    }

    #[test]
    fn another_commit_author_is_credited_but_the_pull_requests_own_is_not() {
        let mut other = commit("Fix", "");
        other.authors[0] = MergeAuthor {
            name: "Lee".into(),
            email: "lee@example.com".into(),
            login: Some("lee".into()),
        };
        let ctx = context("", vec![commit("Start", ""), other]);
        assert_eq!(
            compose_merge_message(3, &ctx, CoAuthors::All).body,
            "- Start\n- Fix\n\nCo-authored-by: Lee <lee@example.com>"
        );
    }

    #[test]
    fn a_rebase_takes_no_message() {
        assert!(MergeMethod::Squash.takes_message());
        assert!(!MergeMethod::Rebase.takes_message());
    }
}
