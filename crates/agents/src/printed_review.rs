use std::path::{Path, PathBuf};

use domain::{
    AgentDescriptor, LaunchAgentRequest, SpawnSpec, StructuredReview, StructuredReviewStyle,
};
use serde_json::Value;

use crate::AgentError;

const MAX_OUTPUT: u64 = 8 * 1024 * 1024;

#[must_use]
pub fn output_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.answer"))
}

pub(crate) fn launch(
    descriptor: &AgentDescriptor,
    req: &LaunchAgentRequest,
    review: &StructuredReview,
    style: &StructuredReviewStyle,
    mut spec: SpawnSpec,
) -> Result<SpawnSpec, AgentError> {
    let prompt = req
        .initial_prompt
        .as_ref()
        .ok_or_else(|| AgentError::InvalidLaunchOptions("a review needs a prompt".into()))?;
    let mut args = spec.args;
    match descriptor.id.as_str() {
        "opencode" => {
            args.insert(0, "run".into());
            args.extend(["--standalone", "--agent", "plan", "--format", "json"].map(String::from));
            let pack = review.add_dir.join("pack.md");
            for file in std::iter::once(&pack).chain(review.slice.iter()) {
                args.extend([
                    style.add_dir_flag.clone(),
                    file.to_string_lossy().into_owned(),
                ]);
            }
        }
        "cursor" => {
            args.extend(["--print", "--mode", "ask", "--output-format", "json"].map(String::from));
            args.extend([
                style.add_dir_flag.clone(),
                review.add_dir.to_string_lossy().into_owned(),
            ]);
        }
        _ => return Err(AgentError::ReviewUnsupported(descriptor.id.clone())),
    }
    args.extend(["--".into(), prompt.clone()]);
    // Keep the PTY's process group and stderr. Only a successful pipeline publishes an answer.
    let script = r#"out=$1
limit=$2
shift 2
umask 077
"$@" </dev/null | /usr/bin/head -c "$limit" > "$out.partial" && /bin/mv "$out.partial" "$out""#;
    spec.args = vec![
        "-o".into(),
        "pipefail".into(),
        "-c".into(),
        script.into(),
        "forge-review".into(),
        output_path(&review.add_dir, &review.session_id)
            .to_string_lossy()
            .into_owned(),
        (MAX_OUTPUT + 1).to_string(),
        spec.program.to_string_lossy().into_owned(),
    ];
    spec.args.extend(args);
    spec.program = "/bin/bash".into();
    Ok(spec)
}

pub fn answer(provider: &str, path: &Path) -> Result<String, String> {
    if !path.is_file() {
        return Err(format!(
            "{provider} did not finish successfully; check its login and review options"
        ));
    }
    let bytes = crate::capped::read(path, MAX_OUTPUT)
        .map_err(|e| format!("cannot read {provider} review: {e}"))?;
    let mut text = String::new();
    for record in serde_json::Deserializer::from_slice(&bytes).into_iter::<Value>() {
        let event = record.map_err(|error| format!("invalid {provider} review output: {error}"))?;
        if event["type"] == "error" || event["is_error"] == true {
            return Err(format!("{provider} reported an error during review"));
        }
        let message = match provider {
            "opencode" if event["type"] == "text" => event["part"]["text"].as_str(),
            "cursor" if event["type"] == "result" => event["result"].as_str(),
            _ => None,
        };
        if let Some(message) = message {
            text.push_str(message);
        }
    }
    if text.is_empty() {
        return Err(format!("{provider} returned no assistant text"));
    }
    Ok(text)
}
