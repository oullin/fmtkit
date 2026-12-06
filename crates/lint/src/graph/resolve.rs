//! Module resolution: relative specifiers, `tsconfig.json` `baseUrl` and
//! `paths`, extension-less and index imports, `.js` written for `.ts`, and
//! platform suffixes.

use std::cell::Cell;
use std::path::Path;

use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

/// Extensions tried, in order, for an import written without one.
const EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "d.ts", "js", "jsx", "mjs", "cjs", "json"];

/// What a specifier names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Files in the repository, or a file outside it when the list is empty.
    Files(Vec<String>),
    /// An npm package, by name.
    Package(String),
    /// A Node.js built-in module.
    Builtin,
    /// A URL or loader scheme fmtkit does not follow, such as `virtual:x`.
    Skipped,
    Unresolved,
}

/// `compilerOptions` that decide resolution, with paths made repository-relative.
#[derive(Debug, Default, Clone)]
pub struct TsConfig {
    base_url: Option<String>,
    /// Pattern, then target templates.
    paths: Vec<(String, Vec<String>)>,
    /// Packages the configuration names in `extends` or `compilerOptions.types`.
    pub packages: Vec<String>,
}

pub struct Resolver<'r> {
    root: &'r Path,
    files: &'r FxHashSet<String>,
    platforms: &'r [String],
    /// Whether to look past the walked files to the disk, for ignored files.
    disk: Cell<bool>,
    tsconfigs: FxHashMap<String, Option<usize>>,
    pub configs: Vec<(String, TsConfig)>,
}

impl<'r> Resolver<'r> {
    pub fn new(root: &'r Path, files: &'r FxHashSet<String>, platforms: &'r [String]) -> Self {
        Self { root, files, platforms, disk: Cell::new(false), tsconfigs: FxHashMap::default(), configs: Vec::new() }
    }

    fn exists(&self, rel: &str) -> bool {
        self.files.contains(rel) || (self.disk.get() && self.root.join(rel).is_file())
    }

    /// Resolve `specifier` as imported from the file at `from`. The walked
    /// files answer almost every lookup; only a miss pays for stat calls,
    /// which find files the walk ignores, such as generated ones.
    pub fn resolve(&mut self, from: &str, specifier: &str) -> Target {
        let target = self.resolve_walked(from, specifier);

        if !matches!(target, Target::Unresolved) {
            return target;
        }

        self.disk.set(true);
        let target = self.resolve_walked(from, specifier);
        self.disk.set(false);

        target
    }

    fn resolve_walked(&mut self, from: &str, specifier: &str) -> Target {
        let specifier = specifier.split('?').next().unwrap_or(specifier);
        let dir = parent(from);

        if specifier.starts_with("./") || specifier.starts_with("../") || specifier == "." || specifier == ".." {
            return match join(dir, specifier) {
                Some(path) => self.files_at(&path),
                None => self.outside(dir, specifier),
            };
        }

        if specifier.starts_with('/') {
            return self.files_at(specifier.trim_start_matches('/'));
        }

        if let Some(rest) = specifier.strip_prefix("node:") {
            return if rest.is_empty() { Target::Unresolved } else { Target::Builtin };
        }

        if specifier.contains(':') {
            return Target::Skipped;
        }

        if let Some(config) = self.tsconfig(dir).map(|at| self.configs[at].1.clone()) {
            if let Some(target) = self.through_paths(&config, specifier) {
                return target;
            }

            if let Some(base) = &config.base_url
                && let Some(path) = join(base, specifier)
                && let Target::Files(files) = self.files_at(&path)
            {
                return Target::Files(files);
            }
        }

        match package_name(specifier) {
            Some(name) if is_builtin(name) => Target::Builtin,
            Some(name) => Target::Package(name.to_owned()),
            None => Target::Unresolved,
        }
    }

    fn outside(&self, dir: &str, specifier: &str) -> Target {
        if self.root.join(dir).join(specifier).exists() { Target::Files(Vec::new()) } else { Target::Unresolved }
    }

    /// A `paths` match, longest prefix first. A match that resolves to no file
    /// falls through to package resolution, as TypeScript does.
    fn through_paths(&self, config: &TsConfig, specifier: &str) -> Option<Target> {
        let mut best: Option<(usize, &str, &str, &[String])> = None;

        for (pattern, targets) in &config.paths {
            let captured = match pattern.split_once('*') {
                None if pattern == specifier => Some((usize::MAX, "")),
                None => None,
                Some((prefix, suffix)) => specifier.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(suffix)).map(|captured| (prefix.len(), captured)),
            };

            if let Some((rank, captured)) = captured
                && best.is_none_or(|(best, ..)| rank > best)
            {
                best = Some((rank, pattern, captured, targets));
            }
        }

        let (_, pattern, captured, targets) = best?;

        for target in targets {
            if let Some(path) = join("", &target.replacen('*', captured, 1))
                && let Target::Files(files) = self.files_at(&path)
            {
                return Some(Target::Files(files));
            }
        }

        // Only a catch-all `*` pattern leaves the specifier to packages.
        (pattern != "*").then_some(Target::Unresolved)
    }

    /// The files a path names: itself, its TypeScript twin for a `.js`
    /// spelling, the first extension that exists, or its index, each with
    /// any platform variants beside it.
    pub fn files_at(&self, path: &str) -> Target {
        if path.is_empty() {
            return self.index(path);
        }

        if self.exists(path) {
            return Target::Files(vec![path.to_owned()]);
        }

        for (written, twins) in [(".js", &["ts", "tsx"][..]), (".jsx", &["tsx"]), (".mjs", &["mts"]), (".cjs", &["cts"])] {
            if let Some(stem) = path.strip_suffix(written) {
                for twin in twins {
                    let candidate = format!("{stem}.{twin}");

                    if self.exists(&candidate) {
                        return Target::Files(vec![candidate]);
                    }
                }
            }
        }

        let found = self.with_extensions(path);

        if !found.is_empty() {
            return Target::Files(found);
        }

        self.package_main(path).unwrap_or_else(|| self.index(path))
    }

    /// The entry a local package directory names in its `package.json`.
    fn package_main(&self, dir: &str) -> Option<Target> {
        let manifest = if dir.is_empty() { "package.json".to_owned() } else { format!("{dir}/package.json") };

        if !self.exists(&manifest) {
            return None;
        }

        let text = std::fs::read_to_string(self.root.join(manifest)).ok()?;
        let json: Value = serde_json::from_str(&text).ok()?;

        ["react-native", "module", "main", "types"].iter().filter_map(|field| json.get(*field).and_then(Value::as_str)).find_map(|main| {
            let path = join(dir, main)?;

            matches!(self.files_at_file(&path), Target::Files(_)).then(|| self.files_at_file(&path))
        })
    }

    /// [`Resolver::files_at`] without the directory fallbacks.
    fn files_at_file(&self, path: &str) -> Target {
        if self.exists(path) {
            return Target::Files(vec![path.to_owned()]);
        }

        let found = self.with_extensions(path);

        if found.is_empty() { Target::Unresolved } else { Target::Files(found) }
    }

    fn index(&self, dir: &str) -> Target {
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let found = self.with_extensions(&format!("{prefix}index"));

        if found.is_empty() { Target::Unresolved } else { Target::Files(found) }
    }

    fn with_extensions(&self, stem: &str) -> Vec<String> {
        let mut found = Vec::new();

        for extension in EXTENSIONS {
            let candidate = format!("{stem}.{extension}");

            if found.is_empty() && self.exists(&candidate) {
                found.push(candidate);
            }

            for platform in self.platforms {
                let candidate = format!("{stem}.{platform}.{extension}");

                if !found.contains(&candidate) && self.exists(&candidate) {
                    found.push(candidate);
                }
            }
        }

        found
    }

    /// The index of the nearest `tsconfig.json` at or above `dir`.
    fn tsconfig(&mut self, dir: &str) -> Option<usize> {
        if let Some(found) = self.tsconfigs.get(dir) {
            return *found;
        }

        let path = if dir.is_empty() { "tsconfig.json".to_owned() } else { format!("{dir}/tsconfig.json") };
        let found = if self.exists(&path) {
            let config = read_tsconfig(self.root, &path);

            self.configs.push((path, config));
            Some(self.configs.len() - 1)
        } else if dir.is_empty() {
            None
        } else {
            self.tsconfig(parent(dir))
        };

        self.tsconfigs.insert(dir.to_owned(), found);
        found
    }
}

/// Read a `tsconfig.json` and the configurations it extends.
fn read_tsconfig(root: &Path, rel: &str) -> TsConfig {
    let mut config = TsConfig::default();
    let mut base_url: Option<String> = None;
    let mut paths: Option<(String, Map)> = None;
    let mut chain = vec![(rel.to_owned(), true)];
    let mut seen = FxHashSet::default();

    // Nearest first: the first configuration that sets a key wins.
    while let Some((at, inside)) = chain.pop() {
        if !seen.insert(at.clone()) || seen.len() > 16 {
            continue;
        }

        let path = if inside { root.join(&at) } else { Path::new(&at).to_path_buf() };
        let Some(json) = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&strip_jsonc(&text)).ok()) else {
            continue;
        };
        let dir = if inside { parent(&at).to_owned() } else { String::new() };
        let options = json.get("compilerOptions");

        if inside {
            if base_url.is_none()
                && let Some(base) = options.and_then(|options| options.get("baseUrl")).and_then(Value::as_str)
            {
                base_url = join(&dir, &format!("./{base}"));
            }
            if paths.is_none()
                && let Some(map) = options.and_then(|options| options.get("paths")).and_then(Value::as_object)
            {
                paths = Some((dir.clone(), map.clone()));
            }
            for name in options.and_then(|options| options.get("types")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                if let Some(package) = package_name(name) {
                    config.packages.push(package.to_owned());
                }
            }
        }

        let extends = match json.get("extends") {
            Some(Value::String(one)) => vec![one.as_str()],
            Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };

        for parent_config in extends.into_iter().rev() {
            if parent_config.starts_with('.') && inside {
                let Some(joined) = join(&dir, parent_config) else { continue };
                let joined = if Path::new(&joined).extension().is_some() || root.join(&joined).is_file() { joined } else { format!("{joined}.json") };

                chain.push((joined, true));
            } else if let Some(package) = package_name(parent_config).filter(|_| inside) {
                config.packages.push(package.to_owned());

                if let Some(found) = node_module(root, &dir, parent_config) {
                    chain.push((found, false));
                }
            }
        }
    }

    config.base_url.clone_from(&base_url);

    if let Some((dir, map)) = paths {
        let base = base_url.unwrap_or(dir);

        for (pattern, targets) in map {
            let targets = targets
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(|target| join(&base, &if target.starts_with('.') { target.to_owned() } else { format!("./{target}") }))
                .collect();

            config.paths.push((pattern, targets));
        }
    }

    config
}

type Map = serde_json::Map<String, Value>;

/// The absolute path of an extended configuration inside `node_modules`.
fn node_module(root: &Path, dir: &str, name: &str) -> Option<String> {
    let mut at = root.join(dir);

    loop {
        let base = at.join("node_modules").join(name);

        for candidate in [base.clone(), base.with_extension("json"), base.join("tsconfig.json")] {
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }

        if at == root || !at.pop() {
            return None;
        }
    }
}

/// JSON with comments and trailing commas, as `tsconfig.json` allows, made
/// plain JSON.
pub fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut string = false;

    while let Some(c) = chars.next() {
        if string {
            out.push(c);

            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                string = false;
            }
            continue;
        }

        match (c, chars.peek()) {
            ('"', _) => {
                string = true;
                out.push(c);
            }
            ('/', Some('/')) => while chars.next_if(|&c| c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                skip_block_comment(&mut chars);
            }
            (',', _) => {
                if !closes_next(chars.clone()) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }

    out
}

type Chars<'t> = std::iter::Peekable<std::str::Chars<'t>>;

fn skip_block_comment(chars: &mut Chars<'_>) {
    while let Some(c) = chars.next() {
        if c == '*' && chars.next_if_eq(&'/').is_some() {
            return;
        }
    }
}

/// Whether the next token after whitespace and comments closes an object or array.
fn closes_next(mut rest: Chars<'_>) -> bool {
    loop {
        match rest.next() {
            Some(c) if c.is_whitespace() => {}
            Some('/') if rest.next_if_eq(&'/').is_some() => while rest.next_if(|&c| c != '\n').is_some() {},
            Some('/') if rest.next_if_eq(&'*').is_some() => skip_block_comment(&mut rest),
            Some('}' | ']') => return true,
            _ => return false,
        }
    }
}

/// The directory part of a repository-relative path; `""` at the root.
pub fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `dir` joined with a relative specifier and normalised; `None` when the
/// result leaves the repository.
pub fn join(dir: &str, specifier: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();

    for part in specifier.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }

    Some(parts.join("/"))
}

/// The package a bare specifier names: `react` for `react/jsx-runtime`,
/// `@scope/name` for `@scope/name/sub`.
pub fn package_name(specifier: &str) -> Option<&str> {
    let mut parts = specifier.splitn(3, '/');
    let first = parts.next().filter(|first| !first.is_empty() && !first.starts_with('.'))?;

    if first.starts_with('@') {
        if first.len() == 1 {
            return None;
        }

        let second = parts.next().filter(|second| !second.is_empty())?;

        Some(&specifier[..first.len() + 1 + second.len()])
    } else {
        Some(first)
    }
}

const BUILTINS: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

pub fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}
