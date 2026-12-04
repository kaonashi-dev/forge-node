//! Talking to a remote: `fetch` and the remote lookups. Everything here goes
//! through [`run_git_network`], not [`crate::run_git`]: its own timeout, `ssh` in
//! batch mode, askpass disabled. See the [`crate::command`] module docs for why
//! that is a deliberate deviation from ADR-008.

use crate::command::{run_git, run_git_network, GitError, GIT_NETWORK_TIMEOUT};
use std::path::Path;
use std::time::Duration;

/// What a fetch actually did, for the message the GUI shows afterwards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchOutcome {
    /// The remote that was fetched.
    pub remote: String,
    /// Refs git reported as updated (its stderr summary), verbatim and
    /// trimmed. Empty when the remote had nothing new.
    pub updated: Vec<String>,
}

/// Whether `repo` has any remote configured at all.
///
/// Cheap enough to call before offering a "Fetch" control: a project with no
/// remote should not be shown one.
///
/// # Errors
/// [`GitError::Io`] / [`GitError::Timeout`] if git cannot be run.
pub fn has_remote(repo: &Path) -> Result<bool, GitError> {
    const ARGS: [&str; 1] = ["remote"];
    let out = run_git(Some(repo), &ARGS)?;
    Ok(out.success() && !out.stdout_trimmed().is_empty())
}

/// The remote to fetch when the caller has no opinion.
///
/// `origin` when it exists, otherwise the first remote configured, otherwise
/// `None`. A repository with exactly one oddly-named remote is common enough
/// (`upstream`, a fork's `me`) that defaulting blindly to `origin` would make
/// the feature look broken there.
///
/// # Errors
/// [`GitError::CommandFailed`] if `git remote -v` fails.
pub fn default_remote(repo: &Path) -> Result<Option<String>, GitError> {
    let remotes = crate::repository::list_remotes(repo)?;
    if remotes.iter().any(|(name, _)| name == "origin") {
        return Ok(Some("origin".to_string()));
    }
    Ok(remotes.into_iter().next().map(|(name, _)| name))
}

/// Fetch `remote` into `repo`, pruning refs that no longer exist upstream.
///
/// `--prune` is on because the whole point of the fetch is to show the user an
/// accurate branch list; keeping a remote-tracking ref for a branch that was
/// merged and deleted last week is precisely the stale row the picker must not
/// offer. Pruning cannot lose work: it only ever removes `refs/remotes/…`, and
/// a local branch that tracked the deleted one stays exactly where it is.
///
/// `--no-tags` keeps a fetch from dragging in a release history nobody asked
/// for on repositories that publish thousands of tags.
///
/// # Errors
/// - [`GitError::InvalidBranchName`] if `remote` looks like a git option.
/// - [`GitError::CommandFailed`] if the fetch fails — the captured stderr is
///   the real message (`Permission denied (publickey)`, `Could not resolve
///   host`), which is what the GUI should show.
/// - [`GitError::Timeout`] if it outlives `timeout`.
pub fn fetch(
    repo: &Path,
    remote: &str,
    timeout: Option<Duration>,
) -> Result<FetchOutcome, GitError> {
    // `remote` reaches the CLI as a bare argument and never went through
    // `check-ref-format`; a value of `--upload-pack=…` would be an argument
    // injection into a command that opens a socket.
    if remote.starts_with('-') {
        return Err(GitError::InvalidBranchName {
            branch: remote.to_string(),
            reason: "remote name may not start with '-' (it would parse as a git option)"
                .to_string(),
        });
    }

    let args = ["fetch", "--prune", "--no-tags", "--", remote];
    let out =
        run_git_network(Some(repo), &args, timeout.unwrap_or(GIT_NETWORK_TIMEOUT))?.ok(&args)?;

    // git reports the ref updates on stderr, one indented line each; stdout is
    // empty for a plain fetch. Anything that is not a ref line ("From <url>")
    // is dropped so the caller gets a list it can count.
    let updated = out
        .stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("From ") && !line.starts_with("remote:")
        })
        .map(String::from)
        .collect();

    tracing::debug!(target: "git", remote, "remote.fetch");
    Ok(FetchOutcome {
        remote: remote.to_string(),
        updated,
    })
}

/// A pull request's head and base, fetched into private refs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedPullRequest {
    pub head: String,
    pub base: String,
}

/// Where [`fetch_pull_request`] reads a pull request from.
#[derive(Clone, Copy, Debug)]
pub enum PullRequestSource<'a> {
    /// A configured remote, with its own transport and credentials.
    Remote(&'a str),
    /// A repository URL whose only credential is `gh`'s login, answered by
    /// `<gh> auth git-credential`; `gh` should be an absolute path, because the
    /// helper's shell inherits the daemon's `PATH`, not the login shell's.
    GhLogin { url: &'a str, gh: &'a Path },
}

/// Fetch pull request `number`'s head from `source` into
/// `refs/forge/review/<number>/<run>/head`, and `base` (the source's `HEAD`
/// when `None`) into `refs/forge/review/<number>/<run>/base`, in one fetch.
/// `run` is a ref component of the caller's, so concurrent fetches of one pull
/// request do not share refs; [`delete_pull_request_refs`] removes them. The
/// checkout's own `HEAD`, branches and remote-tracking refs are untouched.
///
/// # Errors
/// - [`GitError::InvalidBranchName`] if the remote or URL looks like an option
///   or `base` is not a branch name.
/// - [`GitError::NonUtf8Path`] if a [`PullRequestSource::GhLogin`] `gh` is not UTF-8.
/// - [`GitError::CommandFailed`] if the fetch fails or a ref does not resolve.
/// - [`GitError::Timeout`] if the fetch outlives `timeout`.
pub fn fetch_pull_request(
    repo: &Path,
    source: PullRequestSource<'_>,
    number: u32,
    run: &str,
    base: Option<&str>,
    timeout: Duration,
) -> Result<FetchedPullRequest, GitError> {
    let (target, helper) = match source {
        PullRequestSource::Remote(remote) => (remote, None),
        PullRequestSource::GhLogin { url, gh } => (url, Some(gh_credential_config(gh)?)),
    };
    if target.is_empty() || target.starts_with('-') {
        return Err(GitError::InvalidBranchName {
            branch: target.to_string(),
            reason: "remote name may not be empty or start with '-'".to_string(),
        });
    }
    if let Some(base) = base {
        crate::worktree::validate_branch_name(base)?;
    }
    let [head_ref, base_ref] = pull_request_refs(number, run);
    let base_source = base.map_or_else(|| "HEAD".to_string(), |base| format!("refs/heads/{base}"));
    let refspecs = [
        format!("+refs/pull/{number}/head:{head_ref}"),
        format!("+{base_source}:{base_ref}"),
    ];
    let mut args: Vec<&str> = helper.iter().flatten().map(String::as_str).collect();
    // An empty `--refmap` keeps the remote's configured refspec from also
    // updating its remote-tracking refs.
    args.extend(["fetch", "--no-tags", "--refmap=", "--", target]);
    args.extend(refspecs.iter().map(String::as_str));
    run_git_network(Some(repo), &args, timeout)?.ok(&args)?;
    let resolve = |name: &str| -> Result<String, GitError> {
        let commit = format!("{name}^{{commit}}");
        let args = ["rev-parse", "--verify", commit.as_str()];
        let out = run_git(Some(repo), &args)?.ok(&args)?;
        Ok(out.stdout_trimmed().to_string())
    };
    Ok(FetchedPullRequest {
        head: resolve(&head_ref)?,
        base: resolve(&base_ref)?,
    })
}

/// `-c` options making `gh auth git-credential` git's only credential helper.
/// The empty value drops every helper configured before it, the system's
/// `osxkeychain` included, which would otherwise store `gh`'s token; git hands
/// a `!` helper to `sh`, so the path is single-quoted.
fn gh_credential_config(gh: &Path) -> Result<[String; 4], GitError> {
    let gh = gh
        .to_str()
        .ok_or_else(|| GitError::NonUtf8Path(gh.to_path_buf()))?;
    let helper = format!(
        "credential.helper=!'{}' auth git-credential",
        gh.replace('\'', r"'\''")
    );
    Ok([
        "-c".into(),
        "credential.helper=".into(),
        "-c".into(),
        helper,
    ])
}

/// A failed network command in git's and ssh's own words, without the argv
/// (refspecs and private ref names), plus what to do when only the person can
/// fix the cause.
#[must_use]
pub fn network_failure(error: &GitError) -> String {
    let GitError::CommandFailed { stderr, .. } = error else {
        return error.to_string();
    };
    let said = stderr.trim();
    if said.is_empty() {
        return error.to_string();
    }
    let hint = if said.contains("Permission denied (publickey") {
        Some(
            "Forge runs ssh without a terminal, so it cannot ask for a passphrase: \
             load the key into the agent with `ssh-add`.",
        )
    } else if said.contains("Host key verification failed") {
        Some(
            "The host's ssh key does not match ~/.ssh/known_hosts; \
             verify it from a terminal before trusting it.",
        )
    } else {
        None
    };
    match hint {
        Some(hint) => format!("{said}\n{hint}"),
        None => said.to_owned(),
    }
}

fn pull_request_refs(number: u32, run: &str) -> [String; 2] {
    ["head", "base"].map(|side| format!("refs/forge/review/{number}/{run}/{side}"))
}

/// Delete the refs [`fetch_pull_request`] wrote for `run`; a missing one is fine.
///
/// # Errors
/// [`GitError::CommandFailed`] if git cannot delete a ref that exists.
pub fn delete_pull_request_refs(repo: &Path, number: u32, run: &str) -> Result<(), GitError> {
    for name in pull_request_refs(number, run) {
        let args = ["update-ref", "-d", name.as_str()];
        run_git(Some(repo), &args)?.ok(&args)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_rejects_option_like_remote_names() {
        // Never reaches the network: the guard runs before the subprocess.
        let err = fetch(
            Path::new("/nonexistent"),
            "--upload-pack=touch /tmp/x",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, GitError::InvalidBranchName { .. }));
    }

    #[test]
    fn the_gh_helper_is_the_only_credential_git_asks() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let quoted = dir.path().join("it's a dir");
        std::fs::create_dir(&quoted).expect("dir");
        let gh = quoted.join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\n[ \"$*\" = 'auth git-credential get' ] || exit 1\n\
             printf 'username=me\\npassword=from-gh\\n'\n",
        )
        .expect("fake gh");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let config = gh_credential_config(&gh).expect("utf-8");
        let mut args = vec![
            "-c",
            "credential.helper=!echo password=from-an-earlier-helper",
        ];
        args.extend(config.iter().map(String::as_str));
        args.extend(["credential", "fill"]);
        let out = crate::command::run_git_input(
            dir.path(),
            &args,
            b"protocol=https\nhost=github.com\n\n".to_vec(),
            4096,
        )
        .expect("credential fill");
        let filled = String::from_utf8_lossy(&out.stdout);
        assert!(filled.contains("password=from-gh\n"), "{filled}");
    }

    #[test]
    fn a_network_failure_is_said_in_git_words_with_what_to_do() {
        let failed = |stderr: &str| GitError::CommandFailed {
            args: vec!["fetch".into(), "+refs/pull/1/head:refs/forge/x".into()],
            stderr: stderr.into(),
            status: 128,
        };
        let publickey = network_failure(&failed(
            "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
        ));
        assert!(publickey.starts_with("git@github.com: Permission denied (publickey)."));
        assert!(publickey.contains("ssh-add"), "{publickey}");
        assert!(!publickey.contains("refs/forge"), "{publickey}");
        assert!(network_failure(&failed("Host key verification failed.")).contains("known_hosts"));
        assert_eq!(
            network_failure(&failed(
                "fatal: couldn't find remote ref refs/pull/9/head\n"
            )),
            "fatal: couldn't find remote ref refs/pull/9/head"
        );
    }
}
