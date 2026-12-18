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

fn attachments(review: &StructuredReview) -> impl Iterator<Item = PathBuf> + '_ {
    std::iter::once(review.add_dir.join("pack.md")).chain(review.slice.iter().cloned())
}

pub fn prepare_prompt(
    provider: &str,
    review: &StructuredReview,
    mut prompt: String,
) -> Result<String, String> {
    if provider != "opencode" {
        return Ok(prompt);
    }
    for file in attachments(review) {
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid OpenCode review attachment name")?;
        if !file.is_file() || std::fs::File::open(&file).is_err() {
            return Err(format!("OpenCode cannot read the review attachment {name}"));
        }
        // --file embeds the contents. A path in the prompt invites a second, external read.
        prompt = prompt.replace(
            file.to_string_lossy().as_ref(),
            &format!("`{name}` (attached)"),
        );
    }
    prompt.push_str(
        "\n\nUse the review attachments included in this message. Do not open them on disk or search for them with tools.",
    );
    Ok(prompt)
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
            for file in attachments(review) {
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
        return Err(partial_error(provider, path).unwrap_or_else(|| {
            format!("{provider} did not finish successfully; check its login and review options")
        }));
    }
    let bytes = crate::capped::read(path, MAX_OUTPUT)
        .map_err(|e| format!("cannot read {provider} review: {e}"))?;
    let mut text = String::new();
    for record in serde_json::Deserializer::from_slice(&bytes).into_iter::<Value>() {
        let event = record.map_err(|error| format!("invalid {provider} review output: {error}"))?;
        if let Some(error) = review_error(provider, &event) {
            return Err(error);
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

// OpenCode writes a JSON error before exiting nonzero. A partial is never an answer.
fn partial_error(provider: &str, path: &Path) -> Option<String> {
    let partial = path.with_extension("answer.partial");
    if !partial.is_file() {
        return None;
    }
    let bytes = crate::capped::read(&partial, MAX_OUTPUT).ok()?;
    serde_json::Deserializer::from_slice(&bytes)
        .into_iter::<Value>()
        .map_while(Result::ok)
        .find_map(|event| review_error(provider, &event))
}

// Provider messages and response bodies can include secrets. Only persist known diagnoses.
fn review_error(provider: &str, event: &Value) -> Option<String> {
    if event["type"] != "error" && event["is_error"] != true {
        return None;
    }
    if provider == "opencode" {
        let error = &event["error"];
        if error["message"]
            .as_str()
            .is_some_and(|message| message.contains("API key has expired"))
        {
            return Some(
                "The API key used by OpenCode has expired. Replace it or choose another reviewer."
                    .into(),
            );
        }
        if error["type"] == "provider.auth" || error["status"] == 401 {
            return Some("OpenCode authentication failed. Check your credentials.".into());
        }
    }
    Some(format!("{provider} reported an error during review"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_checks_the_pack_and_specialist_attachment_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let mut review = StructuredReview {
            session_id: "review".into(),
            add_dir: dir.path().into(),
            slice: None,
        };
        let pack = dir.path().join("pack.md");
        let slice = dir.path().join("slice-BrokenContract.md");
        let prepare = |review: &StructuredReview| {
            prepare_prompt("opencode", review, format!("Read {}", pack.display()))
        };
        assert!(prepare(&review).unwrap_err().contains("pack.md"));
        std::fs::write(&pack, "diff").unwrap();
        let prompt = prepare(&review).unwrap();
        assert!(prompt.contains("pack.md") && !prompt.contains(&*dir.path().to_string_lossy()));
        review.slice = Some(slice);
        assert!(prepare(&review)
            .unwrap_err()
            .contains("slice-BrokenContract.md"));
    }

    #[test]
    fn a_failed_process_cannot_publish_assistant_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = output_path(dir.path(), "review");
        std::fs::write(
            dir.path().join("review.answer.partial"),
            r#"{"type":"text","part":{"text":"not a successful answer"}}"#,
        )
        .unwrap();
        assert!(answer("opencode", &path).is_err());
    }
}
