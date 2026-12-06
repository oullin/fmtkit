//! `package.json`: declared dependencies, entry files, scripts and subpath
//! imports.

use std::path::Path;

use serde_json::Value;

use super::resolve::{join, parent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Dependencies,
    Dev,
    Optional,
    Peer,
}

impl Section {
    pub const ALL: [(Self, &'static str); 4] =
        [(Self::Dependencies, "dependencies"), (Self::Dev, "devDependencies"), (Self::Optional, "optionalDependencies"), (Self::Peer, "peerDependencies")];

    pub fn key(self) -> &'static str {
        Self::ALL.iter().find(|(section, _)| *section == self).map_or("dependencies", |(_, key)| key)
    }
}

pub struct Dependency {
    pub name: String,
    pub section: Section,
    /// The byte offset of the name in the manifest.
    pub offset: u32,
}

pub struct Manifest {
    /// Repository-relative path of the `package.json`.
    pub rel: String,
    pub dir: String,
    pub name: Option<String>,
    pub dependencies: Vec<Dependency>,
    /// Repository-relative paths named by `main`, `module`, `browser`,
    /// `react-native`, `bin` and `exports`.
    pub entries: Vec<String>,
    pub scripts: Vec<String>,
    imports: Option<Value>,
    pub text: String,
}

impl Manifest {
    pub fn read(root: &Path, rel: &str) -> Option<Self> {
        let text = std::fs::read_to_string(root.join(rel)).ok()?;
        let json: Value = serde_json::from_str(&text).ok()?;
        let dir = parent(rel).to_owned();
        let mut dependencies = Vec::new();

        for (section, key) in Section::ALL {
            let Some(map) = json.get(key).and_then(Value::as_object) else { continue };
            let start = text.find(&format!("\"{key}\"")).unwrap_or(0);

            for name in map.keys() {
                let offset = text[start..].find(&format!("\"{name}\"")).map_or(start, |at| start + at + 1);

                dependencies.push(Dependency { name: name.clone(), section, offset: u32::try_from(offset).unwrap_or(0) });
            }
        }

        let mut entries = Vec::new();

        for field in ["main", "module", "browser", "react-native", "bin", "exports"] {
            if let Some(value) = json.get(field) {
                strings(value, &mut |path| entries.extend(join(&dir, path)));
            }
        }

        let scripts =
            json.get("scripts").and_then(Value::as_object).into_iter().flatten().filter_map(|(_, script)| script.as_str().map(str::to_owned)).collect();

        Some(Self {
            rel: rel.to_owned(),
            dir,
            name: json.get("name").and_then(Value::as_str).map(str::to_owned),
            dependencies,
            entries,
            scripts,
            imports: json.get("imports").cloned(),
            text,
        })
    }

    pub fn declares(&self, name: &str) -> Option<&Dependency> {
        self.dependencies
            .iter()
            .find(|dependency| dependency.name == name && dependency.section != Section::Dev)
            .or_else(|| self.dependencies.iter().find(|dependency| dependency.name == name))
    }

    /// The repository-relative path a `#name` subpath import maps to.
    pub fn subpath(&self, specifier: &str) -> Option<String> {
        let imports = self.imports.as_ref()?.as_object()?;
        let (target, captured) = imports.iter().find_map(|(key, target)| match key.split_once('*') {
            None => (key == specifier).then_some((target, "")),
            Some((prefix, suffix)) => specifier.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(suffix)).map(|captured| (target, captured)),
        })?;
        let mut first = None;

        strings(target, &mut |path| {
            if first.is_none() {
                first = Some(path.replacen('*', captured, 1));
            }
        });

        first.filter(|path| path.starts_with("./")).and_then(|path| join(&self.dir, &path))
    }

    /// The executables a package installed under `node_modules` provides.
    pub fn bins(root: &Path, dir: &str, name: &str) -> Vec<String> {
        let mut at = root.join(dir);

        loop {
            let path = at.join("node_modules").join(name).join("package.json");

            if let Some(json) = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
                return match json.get("bin") {
                    Some(Value::String(_)) => vec![name.rsplit('/').next().unwrap_or(name).to_owned()],
                    Some(Value::Object(map)) => map.keys().cloned().collect(),
                    _ => Vec::new(),
                };
            }

            if at == root || !at.pop() {
                return Vec::new();
            }
        }
    }
}

/// Every string inside `value`, depth first.
fn strings(value: &Value, found: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => found(text),
        Value::Array(items) => items.iter().for_each(|item| strings(item, found)),
        Value::Object(map) => map.values().for_each(|item| strings(item, found)),
        _ => {}
    }
}
