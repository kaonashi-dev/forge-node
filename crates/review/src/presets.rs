use domain::Tier;
use toml::Value;

use crate::config::{Categories, Config, ContextSettings, Strictness, CATEGORIES};
use crate::rules::Rule;

pub const DEFAULT_PRESET: &str = "standard";
pub use domain::CUSTOM_PRESET;
pub const MAX_INSTRUCTIONS_BYTES: usize = 4096;

/// A built-in or a `.forge/review/presets/<id>.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preset {
    pub id: String,
    pub name: String,
    /// One line for the picker; empty when the file gives none.
    pub detail: String,
    pub tier: Option<Tier>,
    /// Rule ids, or `["*"]` for every enabled rule.
    pub rules: Vec<String>,
    /// A partial override of the config's categories.
    pub categories: Vec<(String, bool)>,
    pub instructions: String,
    /// Added to the config's `skills`.
    pub skills: Vec<String>,
}

/// What one run is told and checked against, every layer already applied.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub preset: String,
    /// `Quick` until [`Resolved::auto_tier`] is replaced from the diff.
    pub tier: Tier,
    /// No run, preset or config chose a tier.
    pub auto_tier: bool,
    pub categories: Categories,
    /// Enabled and chosen by the preset; the diff's scope is applied later.
    pub rules: Vec<Rule>,
    pub instructions: String,
    /// Skills the reviewer loads by name before it hunts, at most [`crate::MAX_SKILLS`].
    pub skills: Vec<String>,
    /// How the provider's agent loads a skill, as the prompt names it; the
    /// caller sets it, and clears `skills` for a provider that has none.
    pub skill_tool: String,
    pub language: String,
    pub strictness: Strictness,
    pub max_findings: usize,
    pub min_confidence: f32,
    pub ignore: Vec<String>,
    pub context: ContextSettings,
    pub graph: crate::config::GraphSettings,
    pub auto_approve: crate::config::AutoApprove,
    pub kb_enabled: bool,
    pub notes: Vec<String>,
}

fn preset(
    id: &str,
    name: &str,
    detail: &str,
    tier: Option<Tier>,
    categories: &[(&str, bool)],
    instructions: &str,
) -> Preset {
    Preset {
        id: id.to_owned(),
        name: name.to_owned(),
        detail: detail.to_owned(),
        tier,
        rules: vec!["*".to_owned()],
        categories: categories
            .iter()
            .map(|(name, on)| ((*name).to_owned(), *on))
            .collect(),
        instructions: instructions.to_owned(),
        skills: Vec::new(),
    }
}

/// The same four choices, names and details as the pull-request review recipes
/// (`apps/blood/src/work/review_prompt.blood`); the wording differs
/// because the answer here is the structured JSON the prompt already specifies.
#[must_use]
pub fn builtins() -> Vec<Preset> {
    vec![
        preset(
            DEFAULT_PRESET,
            "Review the change",
            "Correctness, missing tests, and anything that would block a merge.",
            None,
            &[],
            "Review the change the way a careful colleague would before approving it: first \
             whether it does what its intent claims, then what it breaks. Say plainly when it \
             needs a test it does not have, and report only what the reader would have missed.",
        ),
        preset(
            "deep",
            "Deep review",
            "Reads the surrounding code too — design, edge cases, cost.",
            Some(Tier::Deep),
            &CATEGORIES.map(|name| (name, true)),
            "Review the change against the code around it, not only against itself: open the \
             files it touches and their callers. Trace every behaviour its intent claims through \
             each layer it has to cross before anything else. Then look for a case the change \
             does not handle, an \
             invariant it breaks somewhere else, an error path that silently swallows a failure, \
             work that grows with the input where the caller assumed it would not, and a public \
             contract that changed without its callers changing. A finding you cannot make \
             concrete with an input or a state is not a finding.",
        ),
        preset(
            "security",
            "Security review",
            "Input handling, secrets, authorization, injection, resource limits.",
            None,
            &[
                ("security", true),
                ("logic", false),
                ("performance", false),
                ("style", false),
                ("docs", false),
            ],
            "Review the change for security defects only: input that reaches a shell, a query \
             or a path without being bounded or escaped; a secret, token or key in the diff or \
             in a log line; an authorization check that is missing or applied after the effect; \
             an allocation sized by something the caller controls; and a dependency added or \
             bumped without a reason. In each finding's body say what an attacker controls and \
             what they get, and rank by what they get.",
        ),
        preset(
            CUSTOM_PRESET,
            "Custom",
            "Your own wording, remembered for next time.",
            None,
            &[],
            "",
        ),
    ]
}

/// The built-ins followed by `(file name, text)` presets, sorted by name; a
/// repository preset replaces the built-in of the same id in its place.
/// Errors name the file; an invalid file is skipped, an unknown rule id ignored.
#[must_use]
pub fn parse_presets(files: &[(String, String)], rules: &[Rule]) -> (Vec<Preset>, Vec<String>) {
    let mut presets = builtins();
    let mut errors = Vec::new();
    for (name, text) in files {
        let id = name.strip_suffix(".toml").unwrap_or(name);
        match parse_preset(id, text) {
            Ok(mut preset) => {
                preset.rules.retain(|rule| {
                    let known = rule == "*" || rules.iter().any(|known| known.id == *rule);
                    if !known {
                        errors.push(format!("{name}: unknown rule id `{rule}`"));
                    }
                    known
                });
                match presets.iter_mut().find(|other| other.id == preset.id) {
                    Some(builtin) => *builtin = preset,
                    None => presets.push(preset),
                }
            }
            Err(problem) => errors.push(format!("{name}: {problem}")),
        }
    }
    (presets, errors)
}

fn parse_preset(id: &str, text: &str) -> Result<Preset, String> {
    let table = text
        .parse::<toml::Table>()
        .map_err(|error| format!("not valid TOML: {}", error.message()))?;
    let name = match table.get("name") {
        None => id.to_owned(),
        Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_owned(),
        Some(_) => return Err("`name` must be a non-empty string".into()),
    };
    let detail = match table.get("detail") {
        None => String::new(),
        Some(Value::String(detail)) => detail.trim().to_owned(),
        Some(_) => return Err("`detail` must be a string".into()),
    };
    let tier = match table.get("tier").map(|v| v.as_str()) {
        None => None,
        Some(name) => Some(
            name.and_then(Tier::parse)
                .ok_or("`tier` must be quick, standard or deep")?,
        ),
    };
    let rules = match table.get("rules") {
        None => vec!["*".to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("`rules` must be a list of rule ids")?,
        Some(_) => return Err("`rules` must be a list of rule ids".into()),
    };
    let mut categories = Vec::new();
    match table.get("categories") {
        None => {}
        Some(Value::Table(table)) => {
            for (category, value) in table {
                match value.as_bool() {
                    Some(on) if CATEGORIES.contains(&category.as_str()) => {
                        categories.push((category.clone(), on));
                    }
                    _ => {
                        return Err(format!(
                            "`categories.{category}` must be a known category set to true or false"
                        ))
                    }
                }
            }
        }
        Some(_) => return Err("`categories` must be a table".into()),
    }
    let instructions = match table.get("instructions") {
        None => String::new(),
        Some(Value::String(text)) if text.len() <= MAX_INSTRUCTIONS_BYTES => text.trim().to_owned(),
        Some(Value::String(_)) => {
            return Err(format!(
                "`instructions` is over {MAX_INSTRUCTIONS_BYTES} bytes"
            ))
        }
        Some(_) => return Err("`instructions` must be a string".into()),
    };
    let skills = match table.get("skills") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|name| crate::skills::valid_skill_name(name))
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`skills` entry {item} is not a skill name"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("`skills` must be a list of skill names".into()),
    };
    Ok(Preset {
        id: id.to_owned(),
        name,
        detail,
        tier,
        rules,
        categories,
        instructions,
        skills,
    })
}

/// The config's `default_preset` when it names one of `presets`, else
/// [`DEFAULT_PRESET`] and a note saying so.
#[must_use]
pub fn default_preset(config: &Config, presets: &[Preset]) -> (String, Option<String>) {
    if presets
        .iter()
        .any(|preset| preset.id == config.default_preset)
    {
        (config.default_preset.clone(), None)
    } else {
        (
            DEFAULT_PRESET.to_owned(),
            Some(format!(
                "review config: `default_preset` `{}` is not a known preset; {DEFAULT_PRESET} used",
                config.default_preset
            )),
        )
    }
}

/// Apply, from lowest to highest: the config, the preset, then the run's own
/// tier and instructions. The instructions are the config's
/// `base_instructions`, the preset's, then the run's, empty ones skipped.
///
/// # Errors
/// An explicit preset that is not in `presets`, instructions over
/// [`MAX_INSTRUCTIONS_BYTES`], or [`CUSTOM_PRESET`] with no wording from
/// either the preset or the run.
pub fn resolve(
    config: &Config,
    rules: &[Rule],
    presets: &[Preset],
    preset: Option<&str>,
    tier: Option<Tier>,
    instructions: Option<&str>,
) -> Result<Resolved, String> {
    let instructions = instructions.unwrap_or("").trim();
    if instructions.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(format!(
            "instructions are over {MAX_INSTRUCTIONS_BYTES} bytes"
        ));
    }
    let mut notes = Vec::new();
    let id = match preset {
        Some(id) => id.to_owned(),
        None => {
            let (id, note) = default_preset(config, presets);
            notes.extend(note);
            id
        }
    };
    let chosen = presets.iter().find(|p| p.id == id).ok_or_else(|| {
        let known: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
        format!("unknown preset `{id}`; known presets: {}", known.join(", "))
    })?;
    if chosen.id == CUSTOM_PRESET && chosen.instructions.is_empty() && instructions.is_empty() {
        return Err(format!(
            "the `{CUSTOM_PRESET}` preset needs instructions saying what to review"
        ));
    }
    let mut categories = config.categories;
    for (category, on) in &chosen.categories {
        categories.set(category, *on);
    }
    let every = chosen.rules.iter().any(|rule| rule == "*");
    let rules = rules
        .iter()
        .filter(|rule| rule.enabled && (every || chosen.rules.contains(&rule.id)))
        .cloned()
        .collect();
    let instructions = config
        .base_instructions
        .iter()
        .map(|text| text.trim())
        .chain([chosen.instructions.as_str(), instructions])
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let skills = crate::skills::merge(
        [config.skills.as_slice(), chosen.skills.as_slice()],
        &mut notes,
    );
    let tier = tier.or(chosen.tier).or(config.default_tier);
    Ok(Resolved {
        preset: id,
        tier: tier.unwrap_or_default(),
        auto_tier: tier.is_none(),
        categories,
        rules,
        instructions,
        skills,
        skill_tool: String::new(),
        language: config.language.clone(),
        strictness: config.strictness,
        max_findings: config.max_findings,
        min_confidence: config.min_confidence,
        ignore: config.ignore.clone(),
        context: config.context.clone(),
        graph: config.graph.clone(),
        auto_approve: config.auto_approve,
        kb_enabled: config.kb_enabled,
        notes,
    })
}

const AUTO_DEEP_BYTES: usize = 1024 * 1024;
const AUTO_DEEP_FILES: usize = 50;
const AUTO_STANDARD_BYTES: usize = 256 * 1024;
const AUTO_STANDARD_PATHS: [&str; 10] = [
    "auth",
    "security",
    "crypto",
    "secret",
    "token",
    "password",
    "permission",
    "perf",
    "bench",
    "cache",
];

/// `auto`: deep past 1 MiB of patch or 50 files, standard past 256 KiB or for a
/// path that names a sensitive area, else quick.
#[must_use]
pub fn auto_tier(files: &[domain::DiffFile]) -> Tier {
    let bytes: usize = files.iter().map(|file| file.patch.len()).sum();
    if bytes > AUTO_DEEP_BYTES || files.len() > AUTO_DEEP_FILES {
        return Tier::Deep;
    }
    let sensitive = files.iter().any(|file| {
        let path = file.path.to_ascii_lowercase();
        AUTO_STANDARD_PATHS.iter().any(|word| path.contains(word))
    });
    if bytes > AUTO_STANDARD_BYTES || sensitive {
        Tier::Standard
    } else {
        Tier::Quick
    }
}
