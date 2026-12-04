//! Agent skills a review names. The reviewer loads them by name; Forge never
//! reads them, so their text is the provider's to find.

use toml::Value;

pub const MAX_SKILLS: usize = 8;
const MAX_SKILL_NAME: usize = 100;

/// A skill name, plain (`review-standards`) or plugin-qualified
/// (`acme:review-standards`): ASCII letters, digits, `-`, `_`, `.` and `:`,
/// starting with a letter or a digit.
#[must_use]
pub fn valid_skill_name(name: &str) -> bool {
    name.len() <= MAX_SKILL_NAME
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// The valid names of a TOML list; anything else is a note naming `origin`.
pub(crate) fn parse_skills(value: &Value, origin: &str, notes: &mut Vec<String>) -> Vec<String> {
    let Some(items) = value.as_array() else {
        notes.push(format!("{origin}: `skills` must be a list of skill names"));
        return Vec::new();
    };
    let mut skills = Vec::new();
    for item in items {
        match item.as_str().map(str::trim) {
            Some(name) if valid_skill_name(name) => {
                if !skills.iter().any(|known: &String| known == name) {
                    skills.push(name.to_owned());
                }
            }
            _ => notes.push(format!("{origin}: ignored an invalid skill name {item}")),
        }
    }
    skills
}

/// `layers` in order, each name once, at most [`MAX_SKILLS`]; what the cap
/// leaves out is a note.
pub(crate) fn merge<'a>(
    layers: impl IntoIterator<Item = &'a [String]>,
    notes: &mut Vec<String>,
) -> Vec<String> {
    let mut skills: Vec<String> = Vec::new();
    for name in layers.into_iter().flatten() {
        if !skills.contains(name) {
            skills.push(name.clone());
        }
    }
    if skills.len() > MAX_SKILLS {
        let left: Vec<String> = skills.split_off(MAX_SKILLS);
        notes.push(format!(
            "review skills: {} named, at most {MAX_SKILLS}; left out: {}",
            MAX_SKILLS + left.len(),
            left.join(", ")
        ));
    }
    skills
}
