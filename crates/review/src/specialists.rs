use crate::rules::Frontmatter;
use crate::MAX_INSTRUCTIONS_BYTES;

pub const MAX_SPECIALIST_WORDS: usize = 32;
const MAX_WORD_BYTES: usize = 40;

/// One `.forge/review/reviewers/*.md` file: a hypothesis the repository adds to
/// the swarm, hunted like a built-in one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Specialist {
    pub name: String,
    /// The file's body: what the reviewer hunts.
    pub instruction: String,
    /// Identifier words of the diff that choose it, scored like a built-in's signals.
    pub signals: Vec<String>,
    /// Words of a file's path or patch that put the file in its slice; none is every file.
    pub keywords: Vec<String>,
    /// Takes a reviewer on every run, right after the generalist.
    pub always: bool,
}

/// `(file name, text)` pairs, sorted by name, to the enabled specialists and one
/// `"<file name>: <problem>"` error per skipped file. A duplicate name keeps the first file.
#[must_use]
pub fn parse_specialists(files: &[(String, String)]) -> (Vec<Specialist>, Vec<String>) {
    let mut specialists: Vec<Specialist> = Vec::new();
    let mut errors = Vec::new();
    for (name, text) in files {
        match parse_specialist(text) {
            Ok(None) => {}
            Ok(Some(found)) if specialists.iter().any(|other| other.name == found.name) => {
                errors.push(format!("{name}: duplicate reviewer name `{}`", found.name));
            }
            Ok(Some(found)) => specialists.push(found),
            Err(problem) => errors.push(format!("{name}: {problem}")),
        }
    }
    (specialists, errors)
}

/// `None` for a file that sets `enabled: false`.
fn parse_specialist(text: &str) -> Result<Option<Specialist>, String> {
    let front = Frontmatter::parse(text)?;
    let name = front.string("name")?;
    if !domain::Hypothesis::valid_repository_name(&name) {
        return Err(format!(
            "`name` `{name}` must be letters and digits, start with a letter, be at most {} \
             bytes and not be a built-in hypothesis",
            domain::MAX_HYPOTHESIS_NAME
        ));
    }
    if !front.flag("enabled", true)? {
        return Ok(None);
    }
    if front.body.is_empty() {
        return Err("the body is empty: it is what the reviewer hunts".into());
    }
    if front.body.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(format!("the body is over {MAX_INSTRUCTIONS_BYTES} bytes"));
    }
    let signals = words(&front, "signals")?;
    if let Some(word) = signals
        .iter()
        .find(|word| !word.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "`signals` entry `{word}` is not one identifier word (letters and digits)"
        ));
    }
    Ok(Some(Specialist {
        name,
        instruction: front.body.clone(),
        signals,
        keywords: words(&front, "keywords")?
            .into_iter()
            .map(|word| word.to_ascii_lowercase())
            .collect(),
        always: front.flag("always", false)?,
    }))
}

fn words(front: &Frontmatter<'_>, key: &str) -> Result<Vec<String>, String> {
    let words = front.list(key)?.unwrap_or_default();
    if words.len() > MAX_SPECIALIST_WORDS {
        return Err(format!(
            "`{key}` lists {} words, at most {MAX_SPECIALIST_WORDS}",
            words.len()
        ));
    }
    if let Some(word) = words
        .iter()
        .find(|word| word.trim().is_empty() || word.len() > MAX_WORD_BYTES)
    {
        return Err(format!(
            "`{key}` entry `{word}` must be non-empty and at most {MAX_WORD_BYTES} bytes"
        ));
    }
    Ok(words)
}
