use std::path::Path;
use std::time::Duration;

use domain::ResolvedEnvironment;

use crate::commit_message::{answer, opencode_current_model, Answer};
use crate::detection::{run_cancellable, BoundedRun, RunOutcome};

pub const DEFAULT_MODEL: &str = crate::commit_message::CLAUDE_MODEL;
const MAX_OUTPUT: usize = 128 * 1024;

fn args(
    provider: &str,
    model: &str,
    effort: &str,
    env: &mut ResolvedEnvironment,
) -> Option<Vec<String>> {
    if [model, effort]
        .iter()
        .any(|v| v.starts_with('-') || v.len() > 160 || v.chars().any(char::is_whitespace))
    {
        return None;
    }
    match provider {
        "claude" if !model.is_empty() && !model.contains('/') => {
            let mut args = vec![
                "-p",
                "--model",
                model,
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--output-format",
                "json",
                "--system-prompt",
                "Rank review risks. Do not use tools. Return only the requested JSON.",
            ];
            if !effort.is_empty() {
                args.extend(["--effort", effort]);
            }
            Some(args.into_iter().map(str::to_owned).collect())
        }
        "opencode" => {
            let mut model = match model {
                DEFAULT_MODEL | "" => opencode_current_model(env)?,
                id if id.contains('/') => id.to_owned(),
                _ => return None,
            };
            if !model.contains('#') && !effort.is_empty() {
                model.push('#');
                model.push_str(effort);
            }
            // Use a private server so the account and tool policy apply to this run.
            let key = "OPENCODE_CONFIG_CONTENT";
            if env.get(key).is_some() {
                return None;
            }
            env.vars.push((key.into(), r#"{"policies":[{"action":"tool.use","resource":"*","effect":"deny"},{"action":"mcp.use","resource":"*","effect":"deny"}]}"#.into()));
            Some(
                [
                    "--standalone",
                    "run",
                    "--format",
                    "json",
                    "--agent",
                    "plan",
                    "--title",
                    "Forge review router",
                    "--model",
                    &model,
                ]
                .map(str::to_owned)
                .to_vec(),
            )
        }
        _ => None,
    }
}

/// # Errors
/// Only fixed diagnostics may reach coverage, never CLI output or prompt text.
pub fn rank(
    provider: &str,
    program: &Path,
    (model, effort): (&str, &str),
    mut env: ResolvedEnvironment,
    prompt: String,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, &'static str> {
    let args =
        args(provider, model, effort, &mut env).ok_or("unsupported provider or model settings")?;
    let run = BoundedRun {
        program,
        args: &args,
        env: &env,
        cwd: Some(&std::env::temp_dir()),
        input: Some(prompt.into_bytes()),
        timeout,
        cap: MAX_OUTPUT,
    };
    match run_cancellable(run, Some(cancelled)) {
        RunOutcome::TimedOut => Err("timed out"),
        RunOutcome::Exited { status, stdout, .. }
            if status.success() && stdout.len() < MAX_OUTPUT =>
        {
            match answer(provider, &stdout) {
                Answer::Text(text) => Ok(text),
                _ => Err("no usable answer"),
            }
        }
        _ => Err("agent failed or exceeded its output budget"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::env_with_path;

    #[test]
    fn model_and_effort_follow_the_cli() {
        let mut env = env_with_path(Vec::new());
        let claude = args("claude", "claude-opus-5-5", "low", &mut env).unwrap();
        assert!(claude.windows(2).any(|w| w == ["--tools", ""]));
        assert!(claude.windows(2).any(|w| w == ["--effort", "low"]));
        for (id, expected) in [
            (
                "opencode/deepseek-v4.1-flash",
                "opencode/deepseek-v4.1-flash#low",
            ),
            ("openai/gpt-6.3-astra#high", "openai/gpt-6.3-astra#high"),
        ] {
            let mut env = env_with_path(Vec::new());
            let args = args("opencode", id, "low", &mut env).unwrap();
            assert!(args.windows(2).any(|w| w == ["--model", expected]));
            assert!(env
                .get("OPENCODE_CONFIG_CONTENT")
                .unwrap()
                .contains("tool.use"));
        }
    }
}
