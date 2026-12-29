//! Role definitions (spec part 13), walking skeleton slice of M0-09: the builder role.
//!
//! A role is what a station asks a model to do; a registry entry is who does it. Each
//! role is one directory in the factory's own checkout, `roles/<name>/`, holding
//! `role.toml` (its inputs and output) and `prompt.md` (the prompt as plain prose).
//! The role version is a SHA-256 over every file in the directory, and every attempt
//! records it.
//!
//! A role describes and never grants: `role.toml` takes no key beyond the ones below,
//! so it cannot name a model, provider, tool permission or rule row. Roles are read
//! only from the directory the control plane is given, which is never inside a target
//! checkout (fixture MR12).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoleError {
    #[error("role {role}: {detail}")]
    Invalid { role: String, detail: String },
    #[error("role {role}: input `{input}` was not given")]
    MissingInput { role: String, input: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    name: String,
    description: String,
    inputs: Vec<String>,
    output: String,
}

/// One loaded role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    pub description: String,
    pub inputs: Vec<String>,
    pub output: String,
    /// `sha256:<hex>` over every file in the role's directory.
    pub version: String,
    /// Where it was read from.
    pub dir: PathBuf,
    prompt: String,
}

impl Role {
    /// Loads `roles_dir/<name>`. Every entry in the directory must be a regular file
    /// (no symlink, no subdirectory), `role.toml` must hold only the known keys, its
    /// name must be the directory's, and every input must appear in `prompt.md`.
    pub fn load(roles_dir: &Path, name: &str) -> Result<Self, RoleError> {
        let invalid = |detail: String| RoleError::Invalid {
            role: name.to_owned(),
            detail,
        };
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
            return Err(invalid(
                "a role name is lowercase letters and dashes".into(),
            ));
        }
        let dir = roles_dir.join(name);
        let mut files = BTreeMap::new();
        let entries =
            std::fs::read_dir(&dir).map_err(|e| invalid(format!("{}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| invalid(e.to_string()))?;
            let kind = entry.file_type().map_err(|e| invalid(e.to_string()))?;
            let file = entry.file_name().to_string_lossy().into_owned();
            if !kind.is_file() {
                return Err(invalid(format!("{file} is not a regular file")));
            }
            let bytes = std::fs::read(entry.path()).map_err(|e| invalid(format!("{file}: {e}")))?;
            files.insert(file, bytes);
        }
        let text = |file: &str| -> Result<String, RoleError> {
            let bytes = files
                .get(file)
                .ok_or_else(|| invalid(format!("{file} is missing")))?;
            String::from_utf8(bytes.clone()).map_err(|_| invalid(format!("{file} is not UTF-8")))
        };
        let def: Definition =
            toml::from_str(&text("role.toml")?).map_err(|e| invalid(format!("role.toml: {e}")))?;
        let prompt = text("prompt.md")?;
        if def.name != name {
            return Err(invalid(format!("role.toml names `{}`", def.name)));
        }
        if def.inputs.is_empty() {
            return Err(invalid("a role has at least one input".into()));
        }
        for input in &def.inputs {
            if !prompt.contains(&format!("{{{input}}}")) {
                return Err(invalid(format!("prompt.md does not use input `{input}`")));
            }
        }
        // The version covers every file: names and contents, each length-prefixed so
        // no two different directories hash alike.
        let mut hash = Sha256::new();
        for (file, bytes) in &files {
            hash.update((file.len() as u64).to_be_bytes());
            hash.update(file.as_bytes());
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        let version = format!("sha256:{:x}", hash.finalize());
        Ok(Self {
            name: def.name,
            description: def.description,
            inputs: def.inputs,
            output: def.output,
            version,
            dir,
            prompt,
        })
    }

    /// The prompt with every input filled in, in one pass: a value is never read again,
    /// so text in an issue that looks like `{title}` stays as it is. Braces that name no
    /// input are left alone.
    pub fn render(&self, values: &BTreeMap<&str, String>) -> Result<String, RoleError> {
        for input in &self.inputs {
            if !values.contains_key(input.as_str()) {
                return Err(RoleError::MissingInput {
                    role: self.name.clone(),
                    input: input.clone(),
                });
            }
        }
        let mut out = String::with_capacity(self.prompt.len());
        let mut rest = self.prompt.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            match after.find('}') {
                Some(close) if self.inputs.iter().any(|i| i == &after[..close]) => {
                    out.push_str(&values[&after[..close]]);
                    rest = &after[close + 1..];
                }
                _ => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}
