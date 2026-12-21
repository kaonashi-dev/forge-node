//! A commit message drafted by one non-interactive run of an installed agent CLI:
//! the arguments that pick each provider's model at low effort, and how its
//! answer or its error is read back.

use std::path::{Path, PathBuf};
use std::time::Duration;

use domain::ResolvedEnvironment;
use serde_json::Value;

use crate::detection::{run_bounded, BoundedRun, RunOutcome};

/// Claude's model when `[commit_message] model` names none.
pub const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const EFFORT: &str = "low";
const MAX_OUTPUT: usize = 256 * 1024;
const MAX_STATE_FILE: u64 = 64 * 1024;
const MAX_ERROR_CHARS: usize = 300;
/// Replaces Claude Code's agent prompt: this run has no tools and one job.
const CLAUDE_SYSTEM_PROMPT: &str = "You write git commit messages. Answer with the message only.";

#[must_use]
pub fn supported(provider: &str) -> bool {
    matches!(provider, "claude" | "opencode")
}

/// The arguments of one run. `model` is `[commit_message] model`: empty takes
/// Claude Haiku, or the model OpenCode last switched to.
///
/// # Errors
/// A provider that cannot draft commit messages.
pub fn args(provider: &str, model: &str, env: &ResolvedEnvironment) -> Result<Vec<String>, String> {
    let model = model.trim();
    let args: Vec<String> = match provider {
        "claude" => {
            let model = if model.is_empty() {
                CLAUDE_MODEL
            } else {
                model
            };
            [
                "-p",
                "--model",
                model,
                "--effort",
                EFFORT,
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--output-format",
                "json",
                "--system-prompt",
                CLAUDE_SYSTEM_PROMPT,
            ]
            .map(str::to_owned)
            .to_vec()
        }
        "opencode" => {
            let mut args: Vec<String> = [
                "run",
                "--format",
                "json",
                "--agent",
                "plan",
                "--title",
                "Forge commit message",
            ]
            .map(str::to_owned)
            .to_vec();
            let model = if model.is_empty() {
                opencode_current_model(env)
            } else {
                Some(model.to_owned())
            };
            // Without a model OpenCode takes its configured default, and no variant can be named.
            if let Some(model) = model {
                args.push("--model".to_owned());
                args.push(with_low_variant(model));
            }
            args
        }
        other => return Err(format!("{other} cannot draft commit messages")),
    };
    Ok(args)
}

/// OpenCode spells effort as a model variant, `provider/model#low`; a model
/// that already names its variant keeps it.
fn with_low_variant(model: String) -> String {
    if model.contains('#') {
        model
    } else {
        format!("{model}#{EFFORT}")
    }
}

/// The model OpenCode last switched to: the first of `recent` in its state file.
pub(crate) fn opencode_current_model(env: &ResolvedEnvironment) -> Option<String> {
    let state = env
        .get("XDG_STATE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .map(|home| Path::new(home).join(".local/state"))
        })?;
    let path = state.join("opencode/model.json");
    // A FIFO under that name would block `open` forever.
    if !path.is_file() {
        return None;
    }
    let bytes = crate::capped::read(&path, MAX_STATE_FILE).ok()?;
    let state: Value = serde_json::from_slice(&bytes).ok()?;
    let current = &state["recent"][0];
    let provider = current["providerID"].as_str().filter(|id| !id.is_empty())?;
    let model = current["modelID"].as_str().filter(|id| !id.is_empty())?;
    Some(format!("{provider}/{model}"))
}

/// Run `program` once with `prompt` on stdin from `cwd` and return its answer.
///
/// # Errors
/// What went wrong, in words for the person: the provider cannot draft, the run
/// failed to start, timed out, reported an error or answered nothing.
pub fn draft(
    provider: &str,
    program: &Path,
    model: &str,
    env: &ResolvedEnvironment,
    cwd: &Path,
    prompt: &str,
    timeout: Duration,
) -> Result<String, String> {
    let args = args(provider, model, env)?;
    let run = BoundedRun {
        program,
        args: &args,
        env,
        cwd: Some(cwd),
        input: Some(prompt.as_bytes().to_vec()),
        timeout,
        cap: MAX_OUTPUT,
    };
    match run_bounded(run) {
        RunOutcome::TimedOut => Err(format!(
            "{provider} did not answer within {} s",
            timeout.as_secs()
        )),
        RunOutcome::Failed(error) => Err(format!("cannot run {provider}: {error}")),
        RunOutcome::Exited {
            status,
            stdout,
            stderr,
        } => match answer(provider, &stdout) {
            Answer::Text(text) if status.success() => Ok(text),
            Answer::Error(error) => Err(format!("{provider}: {error}")),
            Answer::Text(_) | Answer::Nothing if !status.success() => {
                let detail = clip(&String::from_utf8_lossy(&stderr));
                Err(if detail.is_empty() {
                    format!("{provider} exited with {status}")
                } else {
                    format!("{provider} exited with {status}: {detail}")
                })
            }
            Answer::Text(_) | Answer::Nothing => Err(format!("{provider} answered with no text")),
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Text(String),
    Error(String),
    Nothing,
}

/// Claude prints one result object; OpenCode prints one event per line, and
/// both exit 0 with an error in the JSON for some failures.
pub(crate) fn answer(provider: &str, stdout: &[u8]) -> Answer {
    let mut text = String::new();
    for record in serde_json::Deserializer::from_slice(stdout).into_iter::<Value>() {
        let Ok(event) = record else {
            break;
        };
        match provider {
            "claude" if event["type"] == "result" => {
                let result = event["result"].as_str().unwrap_or_default();
                if event["is_error"] == true {
                    return Answer::Error(clip(result));
                }
                text.push_str(result);
            }
            "opencode" if event["type"] == "error" => {
                let message = event["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown error");
                return Answer::Error(clip(message));
            }
            "opencode" if event["type"] == "text" => {
                text.push_str(event["part"]["text"].as_str().unwrap_or_default());
            }
            _ => {}
        }
    }
    if text.trim().is_empty() {
        Answer::Nothing
    } else {
        Answer::Text(text)
    }
}

/// One line of at most [`MAX_ERROR_CHARS`], for a message the GUI shows.
fn clip(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_ERROR_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{env_with_path, write_script};

    fn env_with(vars: &[(&str, &str)]) -> ResolvedEnvironment {
        let mut env = env_with_path(Vec::new());
        env.vars = vars
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        env
    }

    fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    #[test]
    fn claude_runs_haiku_at_low_effort_without_tools_unless_a_model_is_named() {
        let env = env_with(&[]);
        let args = args("claude", " ", &env).unwrap();
        assert_eq!(after(&args, "--model"), Some(CLAUDE_MODEL));
        assert_eq!(after(&args, "--effort"), Some("low"));
        assert_eq!(after(&args, "--tools"), Some(""));
        assert!(args.contains(&"-p".to_owned()));
        let named = super::args("claude", "claude-sonnet-5-5", &env).unwrap();
        assert_eq!(after(&named, "--model"), Some("claude-sonnet-5-5"));
    }

    #[test]
    fn opencode_takes_the_model_it_last_used_at_the_low_variant() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".local/state/opencode");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("model.json"),
            r#"{"recent":[{"providerID":"openai","modelID":"gpt-6.3-astra"},{"providerID":"x","modelID":"y"}]}"#,
        )
        .unwrap();
        let env = env_with(&[("HOME", home.path().to_str().unwrap())]);
        let args = args("opencode", "", &env).unwrap();
        assert_eq!(args[0], "run");
        assert_eq!(after(&args, "--model"), Some("openai/gpt-6.3-astra#low"));
    }

    #[test]
    fn opencode_keeps_a_named_variant_and_runs_its_default_without_state() {
        let empty = tempfile::tempdir().unwrap();
        let env = env_with(&[("XDG_STATE_HOME", empty.path().to_str().unwrap())]);
        assert_eq!(after(&args("opencode", "", &env).unwrap(), "--model"), None);
        let named = args("opencode", "openai/gpt-6#high", &env).unwrap();
        assert_eq!(after(&named, "--model"), Some("openai/gpt-6#high"));
        let bare = args("opencode", "openai/gpt-6", &env).unwrap();
        assert_eq!(after(&bare, "--model"), Some("openai/gpt-6#low"));
    }

    #[test]
    fn a_provider_without_the_mode_is_refused() {
        assert!(supported("claude") && supported("opencode") && !supported("cursor"));
        assert!(args("cursor", "", &env_with(&[])).is_err());
    }

    #[test]
    fn errors_reported_in_json_win_over_the_exit_status() {
        let claude = br#"{"type":"result","subtype":"success","is_error":true,"result":"There's an issue with the selected model."}"#;
        assert_eq!(
            answer("claude", claude),
            Answer::Error("There's an issue with the selected model.".into())
        );
        let opencode = br#"{"type":"error","error":{"type":"provider.no-route","message":"Variant unavailable for openai/gpt-6: low"}}"#;
        assert_eq!(
            answer("opencode", opencode),
            Answer::Error("Variant unavailable for openai/gpt-6: low".into())
        );
    }

    #[test]
    fn text_is_read_from_each_providers_own_shape() {
        let claude = br#"{"type":"result","is_error":false,"result":"Fix it"}"#;
        assert_eq!(answer("claude", claude), Answer::Text("Fix it".into()));
        let opencode = b"{\"type\":\"step_start\"}\n{\"type\":\"text\",\"part\":{\"text\":\"Add \"}}\n{\"type\":\"text\",\"part\":{\"text\":\"retries\"}}\n";
        assert_eq!(
            answer("opencode", opencode),
            Answer::Text("Add retries".into())
        );
        assert_eq!(answer("opencode", b"not json"), Answer::Nothing);
    }

    #[test]
    fn a_run_reads_the_prompt_from_stdin_and_reports_a_hang_as_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let echo = write_script(
            dir.path(),
            "claude",
            "#!/bin/sh\nread -r line\nprintf '{\"type\":\"result\",\"is_error\":false,\"result\":\"%s\"}' \"$line\"\n",
        );
        let env = env_with_path(vec![PathBuf::from("/bin"), PathBuf::from("/usr/bin")]);
        let text = draft(
            "claude",
            &echo,
            "",
            &env,
            dir.path(),
            "Subject from stdin\n",
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(text, "Subject from stdin");

        let hang = write_script(dir.path(), "slow", "#!/bin/sh\nexec sleep 30\n");
        let error = draft(
            "claude",
            &hang,
            "",
            &env,
            dir.path(),
            "x",
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(error.starts_with("claude did not answer within"), "{error}");
    }

    #[test]
    fn a_failed_exit_without_json_names_its_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let fail = write_script(
            dir.path(),
            "opencode",
            "#!/bin/sh\necho 'not logged in' >&2\nexit 3\n",
        );
        let env = env_with_path(vec![PathBuf::from("/bin"), PathBuf::from("/usr/bin")]);
        let error = draft(
            "opencode",
            &fail,
            "x/y",
            &env,
            dir.path(),
            "x",
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(error.starts_with("opencode exited with"), "{error}");
        assert!(error.ends_with(": not logged in"), "{error}");
    }
}
