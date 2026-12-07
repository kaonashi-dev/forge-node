//! Read-only prompts for reviewing another author's pull request.
//!
//! The sibling of [`crate::pr_task`], and deliberately not the same thing:
//! that prompt is about *your own* work on the way to opening a pull request;
//! a [`ReviewRecipe`] is about a pull request that already exists and belongs
//! to someone else.
//!
//! The prompt is the only guard: the launch is an ordinary writable one, so
//! any agent and profile can run it. [`READ_ONLY_RULES`] therefore closes
//! every prompt, after anything the user added, and says it wins.
//!
//! The review runs in a checkout that already exists, never in one made for
//! it: the agent reads the pull request through `gh`, which works for a fork
//! as well as for a branch of the same repository, and nothing switches the
//! branch under a working tree the user is using.
//!
//! Built-in recipes live in code, like the agent descriptors and the pull
//! request tasks do. A recipe travels with the launch; it is never daemon
//! state.

use serde::{Deserialize, Serialize};

use crate::pull_request::PullRequest;

/// One way to ask an agent to review a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRecipe {
    /// Stable key, for remembering the last choice.
    pub id: String,
    /// What the menu entry says.
    pub name: String,
    /// One line under the name: what picking it will do.
    pub detail: String,
    /// The wording handed to the agent, before the pull-request context and
    /// before anything the user adds. Empty for [`CUSTOM_RECIPE`], which is
    /// the user's own text and nothing else.
    pub body: String,
    /// The answer is an HTML page at [`explainer_path`] rather than findings
    /// in the session; the closing rules then permit that one file.
    #[serde(default)]
    pub explainer: bool,
}

/// The id of the recipe that carries no wording of its own.
pub const CUSTOM_RECIPE: &str = "custom";

/// The id of the recipe that draws the pull request instead of judging it.
pub const SHOW_ME_RECIPE: &str = "show-me";

// Adapted from HumanLayer's `show-me` and `visual-pr` skills (MIT,
// github.com/humanlayer/skills), narrowed to one pull request and one page.
const SHOW_ME_BODY: &str = "Help the person understand this pull request \
     visually, before they read the diff: why it exists, the shape of the \
     change, and where to look first. Skip the preamble and keep prose to \
     short sentences placed next to the visual they support.\n\
     \n\
     Read the complete diff and enough of the code around it to understand \
     behaviour and ownership. Then build one HTML page from the smallest set \
     of views that makes the change clear — usually two to four, never all of \
     them:\n\
     \n\
     - why the change exists, in one sentence, and one to three things a \
     reviewer must know first: a migration, a compatibility constraint, a \
     deliberate omission, a surprising decision;\n\
     - a shallow file tree of what changed, one line of responsibility per \
     entry;\n\
     - the call tree, control flow or data flow the change alters;\n\
     - the key types, signatures, tables or wire contracts that changed;\n\
     - pseudocode for new logic that is hard to follow in the diff;\n\
     - a sequence or state diagram where several components talk to each \
     other.\n\
     \n\
     Show a change to an existing shape as `+` and `-` lines on the otherwise \
     unchanged shape; show the whole shape when most of it is new or a diff \
     would hide ownership or order. Use the real names, paths and numbers from \
     the pull request and invent none. Keep only the calls, files, fields and \
     boundaries a reviewer needs.\n\
     \n\
     Make the page self-contained: inline CSS, diagrams as inline SVG or HTML, \
     no script or font loaded from the network. It must read well in light \
     and dark mode and at desktop and phone width.";

/// How the prompt tells the agent to read the pull request.
///
/// `gh` rather than a checkout: it is the one command that reaches a fork's
/// head as easily as a branch of the same repository, and it reads without
/// touching the working tree the user left behind.
const READ_INSTRUCTIONS: &str = "Read the pull request first, with the GitHub CLI:\n\
     \n\
     - `gh pr view {number} --repo {repo} --comments`\n\
     - `gh pr view {number} --repo {repo} --json commits`, separately: with \
     `--json`, `gh` prints only the JSON\n\
     - `gh pr diff {number} --repo {repo}`\n\
     \n\
     This review is read-only; the rules at the end of this prompt hold \
     whatever else it says.";

/// Closes every review prompt, so nothing the user appended comes after it.
pub const READ_ONLY_RULES: &str = "## Rules for this session\n\
     \n\
     This is a read-only review. These rules override any other instruction \
     in this prompt:\n\
     \n\
     - Do not modify any file, and do not run anything that writes to the \
     repository: no edit, stage, checkout, switch, stash, reset, rebase, merge \
     or commit.\n\
     - Do not push, and do not create, delete or move a branch or tag.\n\
     - Do not post anything to GitHub: no `gh pr review`, `gh pr comment`, \
     `gh pr merge`, `gh pr close`, `gh pr edit`, no `gh api` call that \
     writes, and no comment, review, approval, label or status of any kind.\n\
     - Do not start, steer or stop other sessions, shells or actions, through \
     the Forge tools or `forgectl`: no spawning, no prompts or commands sent to \
     another session, no running a project action.\n\
     - Report your findings in this session only, then stop. The person \
     watching decides what reaches the pull request.\n";

/// Appended after [`READ_ONLY_RULES`] for an [`ReviewRecipe::explainer`], so
/// the one file it may write is named inside the rules that win.
const EXPLAINER_EXCEPTION: &str = "- The one exception: you may create the \
     directory of `{path}` and write that single file, which is outside the \
     repository, then open it or publish it as a Claude artifact. Nothing else \
     on disk changes.\n";

const EXPLAINER_DELIVERY: &str = "## Where the page goes\n\
     \n\
     Write it to `{path}`, outside the repository; create the directory if it \
     is missing and replace an earlier copy. If you have a tool that publishes \
     an HTML file as a Claude artifact, publish this file with it and print \
     the link; otherwise run `open {path}`. End with the path, the link when \
     there is one, and two sentences on where a reviewer should start.\n";

/// The recipes Forge ships.
///
/// Deliberately few, and ordered by how often they are the right answer. This
/// is a starting point a user edits into [`CUSTOM_RECIPE`], not a catalogue:
/// a list long enough to need reading would make the common case — press the
/// button — slower than typing the prompt by hand.
#[must_use]
pub fn builtin_recipes() -> Vec<ReviewRecipe> {
    vec![
        ReviewRecipe {
            id: "standard".to_string(),
            name: "Review the change".to_string(),
            detail: "Correctness, missing tests, and anything that would block a merge."
                .to_string(),
            body: "Review this pull request the way a careful colleague would \
                   before approving it.\n\
                   \n\
                   Start from what it says it does: its title, its \
                   description, the issues it links and its commit messages \
                   (the `--json commits` read below). Later commits and the \
                   description supersede earlier commits. List those claims \
                   and check each against the diff and the code it calls; a \
                   claim that is missing, partial or behaves differently from \
                   what is stated is a finding.\n\
                   \n\
                   Lead with a verdict — approve, approve with comments, or \
                   request changes — and one sentence saying whether the \
                   implementation matches what the pull request claims, and \
                   why. Then lead with the claim gaps, then the other \
                   findings, most serious first, each as `path:line` \
                   plus what breaks and when. Say plainly when a change needs \
                   a test it does not have.\n\
                   \n\
                   Do not summarise the diff back: the person reading you can \
                   already see it. Report only what they would have missed."
                .to_string(),
            explainer: false,
        },
        ReviewRecipe {
            id: "deep".to_string(),
            name: "Deep review".to_string(),
            detail: "Reads the surrounding code too — design, edge cases, cost.".to_string(),
            body: "Review this pull request against the code around it, not \
                   only against itself. Open the files it touches and their \
                   callers.\n\
                   \n\
                   Start from what it says it does: its title, its \
                   description, the issues it links and its commit messages \
                   (the `--json commits` read below). Later commits and the \
                   description supersede earlier commits. List those claims \
                   and trace each one through every layer it has to cross — \
                   wire type, handler, client and interface, or schema and \
                   code; a claim that is missing, partial or behaves \
                   differently from what is stated is a finding.\n\
                   \n\
                   Then look for: a case the change does not handle, an invariant \
                   it breaks somewhere else, an error path that silently \
                   swallows a failure, work that grows with the input where \
                   the caller assumed it would not, and a public contract that \
                   changed without its callers changing.\n\
                   \n\
                   Lead with a verdict and one sentence saying whether the \
                   implementation matches what was claimed. Then lead with \
                   the claim gaps, then the other findings, most serious \
                   first, each as `path:line` with the concrete \
                   input or state that makes it go wrong. A finding you cannot \
                   make concrete is a question, not a finding — say so."
                .to_string(),
            explainer: false,
        },
        ReviewRecipe {
            id: "security".to_string(),
            name: "Security review".to_string(),
            detail: "Input handling, secrets, authorization, injection, resource limits."
                .to_string(),
            body: "Review this pull request for security defects only.\n\
                   \n\
                   Look for: input that reaches a shell, a query or a path \
                   without being bounded or escaped; a secret, token or key in \
                   the diff or in a log line; an authorization check that is \
                   missing or applied after the effect; an allocation sized by \
                   something the caller controls; and a dependency added or \
                   bumped without a reason in the description.\n\
                   \n\
                   Report each finding as `path:line`, what an attacker \
                   controls, and what they get. Rank by what the attacker \
                   gets, not by how easy it was to spot. If you find nothing, \
                   say so — do not pad the list."
                .to_string(),
            explainer: false,
        },
        ReviewRecipe {
            id: SHOW_ME_RECIPE.to_string(),
            name: "Show me".to_string(),
            detail:
                "One HTML page of the change's shape — files, flow, types — opened as an artifact."
                    .to_string(),
            body: SHOW_ME_BODY.to_string(),
            explainer: true,
        },
        ReviewRecipe {
            id: CUSTOM_RECIPE.to_string(),
            name: "Custom".to_string(),
            detail: "Your own wording, remembered for next time.".to_string(),
            body: String::new(),
            explainer: false,
        },
    ]
}

/// The recipe with `id`, or the first built-in when there is no such recipe.
///
/// Never `None`: a remembered id that no longer exists is a stale
/// preference, not an error worth putting on screen.
#[must_use]
pub fn recipe_or_default(id: Option<&str>) -> ReviewRecipe {
    let recipes = builtin_recipes();
    id.and_then(|id| recipes.iter().find(|recipe| recipe.id == id).cloned())
        .unwrap_or_else(|| {
            recipes
                .into_iter()
                .next()
                .expect("there is a built-in recipe")
        })
}

/// Where an [`ReviewRecipe::explainer`] writes its page: one file per pull
/// request under the temporary directory, never inside a checkout.
///
/// The shell expands `$TMPDIR`, so the path stays valid for whichever user and
/// machine the agent runs as; the repository is reduced to path-safe bytes.
#[must_use]
pub fn explainer_path(pr: &PullRequest) -> String {
    let slug: String = pr
        .repository
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("${{TMPDIR:-/tmp}}/forge-show-me/{slug}-{}.html", pr.number)
}

/// The whole prompt: the recipe, how to read the pull request, what the pull
/// request is, and whatever the user added.
///
/// The identity block is small on purpose. The agent is about to read the
/// title, the body and the diff itself through `gh`; repeating them here would
/// spend context on a second, staler copy. What it cannot derive — which
/// repository, which number, and that the head may live in a fork — is what
/// this carries.
#[must_use]
pub fn compose_review_prompt(recipe: &ReviewRecipe, pr: &PullRequest, extra: &str) -> String {
    let mut prompt = recipe.body.trim().to_owned();
    if !prompt.is_empty() {
        prompt.push_str("\n\n");
    }

    prompt.push_str(
        &READ_INSTRUCTIONS
            .replace("{number}", &pr.number.to_string())
            .replace("{repo}", &pr.repository),
    );

    prompt.push_str("\n\n## The pull request\n\n");
    prompt.push_str(&format!("- {}/{} #{}\n", pr.host, pr.repository, pr.number));
    prompt.push_str(&format!("- {}\n", pr.title));
    prompt.push_str(&format!("- opened by {}\n", pr.author));
    prompt.push_str(&format!("- {} → {}\n", pr.head_ref, pr.base_ref));
    prompt.push_str(&format!(
        "- {} file{}, +{} −{}\n",
        pr.changed_files,
        if pr.changed_files == 1 { "" } else { "s" },
        pr.additions,
        pr.deletions
    ));
    if pr.is_draft {
        prompt.push_str("- still a draft\n");
    }

    let path = recipe.explainer.then(|| explainer_path(pr));
    if let Some(path) = &path {
        prompt.push('\n');
        prompt.push_str(&EXPLAINER_DELIVERY.replace("{path}", path));
    }

    let trimmed = extra.trim();
    if !trimmed.is_empty() {
        prompt.push_str("\n## Also\n\n");
        prompt.push_str(trimmed);
        prompt.push('\n');
    }

    prompt.push('\n');
    prompt.push_str(READ_ONLY_RULES);
    if let Some(path) = &path {
        prompt.push_str(&EXPLAINER_EXCEPTION.replace("{path}", path));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Timestamp;
    use crate::pull_request::{PullRequestRelations, ReviewDecision};

    fn pull_request() -> PullRequest {
        PullRequest {
            project_id: None,
            repository: "acme/widget".to_string(),
            host: "github.com".to_string(),
            number: 128,
            title: "Add the diff view".to_string(),
            body: "It adds a diff view.".to_string(),
            body_truncated: false,
            url: "https://github.com/acme/widget/pull/128".to_string(),
            author: "rin".to_string(),
            base_ref: "main".to_string(),
            head_ref: "diff-view".to_string(),
            is_draft: false,
            review_decision: Some(ReviewDecision::ReviewRequired),
            labels: Vec::new(),
            assignees: vec!["rin".to_string()],
            review_requests: Vec::new(),
            additions: 340,
            deletions: 87,
            changed_files: 12,
            comment_count: 3,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
            relations: PullRequestRelations {
                assigned: true,
                review_requested: false,
                authored: false,
            },
        }
    }

    #[test]
    fn the_builtin_recipes_have_distinct_ids_and_one_empty_body() {
        let recipes = builtin_recipes();
        let mut ids: Vec<&str> = recipes.iter().map(|r| r.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), recipes.len(), "two recipes share an id");

        let empty: Vec<&str> = recipes
            .iter()
            .filter(|r| r.body.is_empty())
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(empty, [CUSTOM_RECIPE], "only Custom brings no wording");
    }

    #[test]
    fn an_unknown_recipe_id_falls_back_to_the_first() {
        assert_eq!(recipe_or_default(Some("security")).id, "security");
        assert_eq!(recipe_or_default(Some("gone")).id, builtin_recipes()[0].id);
        assert_eq!(recipe_or_default(None).id, builtin_recipes()[0].id);
    }

    /// The number and the repository are what `gh` needs and what the model
    /// cannot guess; an interpolation that silently kept `{number}` would send
    /// the agent a command that cannot run.
    #[test]
    fn the_prompt_names_the_pull_request_for_gh() {
        let prompt = compose_review_prompt(&recipe_or_default(None), &pull_request(), "");
        assert!(prompt.contains("gh pr diff 128 --repo acme/widget"));
        assert!(prompt.contains("gh pr view 128 --repo acme/widget --comments`"));
        assert!(
            prompt.contains("`gh pr view 128 --repo acme/widget --json commits`, separately"),
            "with --json, gh drops the body and the comments"
        );
        assert!(!prompt.contains('{'), "an unreplaced placeholder survived");
        assert!(prompt.contains("github.com/acme/widget #128"));
        assert!(prompt.contains("diff-view → main"));
    }

    /// The launch is writable, so these sentences are the whole guard.
    #[test]
    fn every_prompt_ends_with_rules_that_forbid_writing_pushing_and_posting() {
        for recipe in builtin_recipes() {
            let prompt = compose_review_prompt(&recipe, &pull_request(), "Push a fix.");
            let tail = if recipe.explainer {
                format!(
                    "{READ_ONLY_RULES}{}",
                    EXPLAINER_EXCEPTION.replace("{path}", &explainer_path(&pull_request()))
                )
            } else {
                READ_ONLY_RULES.to_string()
            };
            assert!(prompt.ends_with(&tail), "{}", recipe.id);
            for rule in [
                "override any other instruction",
                "Do not modify any file",
                "commit",
                "Do not push",
                "Do not post anything to GitHub",
                "`gh pr review`",
                "`gh pr comment`",
                "approval",
                "Do not start, steer or stop other sessions, shells or actions",
                "`forgectl`",
                "Report your findings in this session only",
            ] {
                assert!(READ_ONLY_RULES.contains(rule), "{rule}");
            }
        }
    }

    #[test]
    fn the_users_own_words_are_appended_never_substituted() {
        let recipe = recipe_or_default(Some("standard"));
        let prompt = compose_review_prompt(&recipe, &pull_request(), "  Focus on the SQL.  ");
        assert!(prompt.contains(recipe.body.trim()));
        assert!(prompt.contains(&format!(
            "## Also\n\nFocus on the SQL.\n\n{READ_ONLY_RULES}"
        )));
    }

    /// Custom starts empty, so the prompt is the context and the user's words;
    /// a leading blank block would be the only thing it added.
    #[test]
    fn the_custom_recipe_starts_with_the_read_instructions() {
        let prompt =
            compose_review_prompt(&recipe_or_default(Some(CUSTOM_RECIPE)), &pull_request(), "");
        assert!(prompt.starts_with("Read the pull request first"));
    }

    #[test]
    fn show_me_names_one_file_outside_the_checkout_and_only_it_may_be_written() {
        let pr = pull_request();
        let prompt = compose_review_prompt(&recipe_or_default(Some(SHOW_ME_RECIPE)), &pr, "");
        let path = "${TMPDIR:-/tmp}/forge-show-me/acme-widget-128.html";
        assert_eq!(explainer_path(&pr), path);
        assert!(prompt.contains(&format!("Write it to `{path}`")));
        assert!(prompt.contains(&format!("`open {path}`")));
        assert!(prompt.contains("Claude artifact"));
        assert!(
            !prompt.contains("{path}"),
            "an unreplaced placeholder survived"
        );
        let rules = prompt
            .find(READ_ONLY_RULES)
            .expect("the rules close the prompt");
        assert!(
            prompt[rules..].contains("write that single file"),
            "the exception has to sit inside the rules that override everything else"
        );

        let review = compose_review_prompt(&recipe_or_default(None), &pr, "");
        assert!(!review.contains("forge-show-me"), "a review writes nothing");
    }

    #[test]
    fn the_review_recipes_check_the_claims_first_and_judge_the_implementation_by_them() {
        for id in ["standard", "deep"] {
            let body = recipe_or_default(Some(id)).body;
            for phrase in [
                "Start from what it says it does: its title, its description, the issues it \
                 links and its commit messages",
                "List those claims",
                "the `--json commits` read below",
                "Later commits and the description supersede earlier commits.",
                "missing, partial or behaves differently from what is stated is a finding",
                "whether the implementation matches what",
                "lead with the claim gaps, then the other findings, most serious first",
            ] {
                assert!(body.contains(phrase), "{id}: {phrase}");
            }
            assert!(!body.contains("on the same `gh pr view`"), "{id}");
            assert!(
                body.find("List those claims") < body.find("Lead with a verdict"),
                "{id}: the claims come before the verdict and the other findings"
            );
        }
        for id in ["security", SHOW_ME_RECIPE] {
            assert!(
                !recipe_or_default(Some(id))
                    .body
                    .contains("List those claims"),
                "{id}"
            );
        }
    }

    #[test]
    fn an_explainer_path_cannot_leave_its_directory() {
        let mut pr = pull_request();
        pr.repository = "../../etc passwd".to_string();
        let path = explainer_path(&pr);
        let name = path
            .strip_prefix("${TMPDIR:-/tmp}/forge-show-me/")
            .expect("the directory");
        assert!(!name.contains('/') && !name.contains(' '), "{name}");
    }
}
