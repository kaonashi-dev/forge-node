use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use toml_edit::{DocumentMut, Item, Table, Value};

const LIMIT: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub fields: Vec<Field>,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub key: String,
    pub value: String,
    pub kind: Kind,
    pub pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Toggle,
    Number,
    Text,
}

impl Field {
    pub fn parse(&self, text: &str) -> Result<Value, String> {
        match self.kind {
            Kind::Text => Ok(Value::from(text)),
            Kind::Toggle => text
                .parse::<bool>()
                .map(Value::from)
                .map_err(|_| format!("Invalid switch: {}", self.key)),
            Kind::Number => {
                let range = match self.key.as_str() {
                    "terminal.scrollback_lines" => 0..=100_000,
                    "review.reviewers" => 1..=8,
                    _ => 0..=u32::MAX,
                };
                let value = text
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| range.contains(n))
                    .ok_or_else(|| {
                        format!(
                            "{} must be a whole number from {} to {}.",
                            self.key,
                            range.start(),
                            range.end()
                        )
                    })?;
                Ok(Value::from(i64::from(value)))
            }
        }
    }
}

fn read(path: &Path) -> io::Result<String> {
    match path.metadata() {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::other("config.toml is not a regular file"));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
        _ => {}
    }
    let mut source = String::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut source)?;
    check_size(&source)?;
    Ok(source)
}

fn check_size(source: &str) -> io::Result<()> {
    if source.len() as u64 > LIMIT {
        return Err(io::Error::other(
            "Files over 1 MiB must be edited externally.",
        ));
    }
    Ok(())
}

fn revision(source: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    source.hash(&mut hash);
    hash.finish()
}

fn document(source: &str) -> io::Result<DocumentMut> {
    source
        .parse()
        .map_err(|_| io::Error::other("Invalid TOML. Fix config.toml in the editor, then reload."))
}

fn scalar(item: &Item) -> Option<(Kind, String)> {
    match item.as_value()? {
        Value::Boolean(v) => Some((Kind::Toggle, v.value().to_string())),
        Value::Integer(v) => Some((Kind::Number, v.value().to_string())),
        Value::String(v) => Some((Kind::Text, v.value().clone())),
        _ => None,
    }
}

impl Snapshot {
    pub fn load(path: &Path, effective: &str) -> Result<Self, String> {
        let source = read(path).map_err(|e| e.to_string())?;
        Self::from_source(&source, effective).map_err(|e| e.to_string())
    }

    pub fn from_source(source: &str, effective: &str) -> io::Result<Self> {
        let disk = document(source)?;
        let running = document(effective)?;
        let mut fields = Vec::new();
        // Only the daemon's public scalar keys. Nested LSP options may contain credentials.
        for (section, table) in running.iter() {
            let Some(table) = table.as_table() else {
                continue;
            };
            for (name, item) in table.iter() {
                let Some((kind, current)) = scalar(item) else {
                    continue;
                };
                let key = format!("{section}.{name}");
                if matches!(
                    key.as_str(),
                    "terminal.font_family"
                        | "git.auto_fetch_secs"
                        | "orchestration.keep_closed_runs_days"
                ) {
                    continue;
                }
                let saved = disk.get(section).and_then(|t| t.get(name));
                let value = match saved {
                    Some(item) => scalar(item)
                        .filter(|(ty, _)| *ty == kind)
                        .map(|(_, v)| v)
                        .ok_or_else(|| {
                            io::Error::other(format!(
                                "Invalid type for {key}. Edit config.toml, then reload."
                            ))
                        })?,
                    None => current.clone(),
                };
                fields.push(Field {
                    key,
                    kind,
                    pending: value != current,
                    value,
                });
            }
        }
        Ok(Self {
            fields,
            revision: revision(source),
        })
    }
}

#[derive(Debug)]
pub struct Changes {
    pub path: PathBuf,
    pub revision: u64,
    pub edits: Vec<(String, Value)>,
}

impl Changes {
    pub fn save(self) -> io::Result<()> {
        let source = read(&self.path)?;
        if revision(&source) != self.revision {
            return Err(io::Error::other(
                "config.toml changed outside Forge. Discard your edits and reload before saving.",
            ));
        }
        let mut doc = document(&source)?;
        for (key, mut value) in self.edits {
            let (section, name) = key
                .split_once('.')
                .ok_or_else(|| io::Error::other("Invalid configuration key"))?;
            let table = doc
                .entry(section)
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or_else(|| io::Error::other(format!("Expected a table for {section}")))?;
            if let Some(previous) = table.get_mut(name).and_then(Item::as_value_mut) {
                *value.decor_mut() = previous.decor().clone();
                *previous = value;
            } else {
                table.insert(name, Item::Value(value));
            }
        }
        let output = doc.to_string();
        check_size(&output)?;
        let path = if self.path.is_symlink() {
            self.path.canonicalize()?
        } else {
            self.path
        };
        let dir = parent(&path)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(output.as_bytes())?;
        if let Ok(meta) = path.metadata() {
            file.as_file().set_permissions(meta.permissions())?;
        }
        file.persist(path)?;
        Ok(())
    }
}

fn parent(path: &Path) -> io::Result<&Path> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing config directory"))?;
    fs::create_dir_all(dir)?;
    Ok(dir)
}

#[derive(Debug, Clone, Copy)]
pub enum OpenWith {
    Finder,
    Editor,
}

pub fn open(path: &Path, target: OpenWith) -> io::Result<()> {
    parent(path)?;
    if !path.try_exists()? {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
    }
    let flag = match target {
        OpenWith::Finder => "-R",
        OpenWith::Editor => "-t",
    };
    let status = Command::new("/usr/bin/open")
        .args([flag, "--"])
        .arg(path)
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "Could not open {} ({status})",
            path.display()
        )));
    }
    Ok(())
}
