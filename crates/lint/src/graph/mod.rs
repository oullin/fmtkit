//! The project graph: every script module in the repository, the imports
//! between them and the packages they use. It finds files no entry reaches,
//! exports nothing imports, imports that resolve to nothing, import and
//! re-export cycles, and `package.json` dependencies that are unused,
//! unlisted, or dev-only but imported from production code.

mod cycles;
mod facts;
mod globs;
mod manifest;
mod resolve;

use std::path::Path;

use ignore::gitignore::Gitignore;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use fmtkit_core::{Diagnostic, LineIndex, Severity};

use facts::{Facts, Kind, Uses};
use globs::{Globs, names_match};
use manifest::{Manifest, Section};
use resolve::{Resolver, Target, parent};

/// A `[graph]` setting that cannot be used.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct GraphError(String);

/// A configured graph pass. Build it before a run so a bad setting stops the
/// run before anything is written.
pub struct Graph {
    config: fmtkit_config::Graph,
    entry: Globs,
    ignore: Globs,
    test: Globs,
    tooling: Globs,
    exempt: Vec<(String, Gitignore)>,
}

/// One module of the graph.
struct Module {
    rel: String,
    facts: Facts,
    lines: LineIndex,
    /// Per import: where it leads.
    targets: Vec<Target>,
}

/// A finding before its severity and exemptions are applied.
struct Found {
    check: &'static str,
    file: String,
    line: u32,
    column: u32,
    message: String,
}

impl Graph {
    pub fn new(config: &fmtkit_config::Graph) -> Result<Self, GraphError> {
        let globs = |key: &str, patterns: &[String]| Globs::new(key, patterns).map_err(GraphError);
        let mut exempt = Vec::new();

        for entry in &config.exempt {
            let matcher = crate::exempt::matcher(&entry.paths).map_err(|(pattern, message)| GraphError(format!("graph.exempt: {pattern}: {message}")))?;

            exempt.push((entry.rule.clone(), matcher));
        }

        Ok(Self {
            config: config.clone(),
            entry: globs("entry", &config.entry)?,
            ignore: globs("ignore", &config.ignore)?,
            test: globs("test", &config.test)?,
            tooling: globs("tooling", &config.tooling)?,
            exempt,
        })
    }

    /// Build the graph of the repository at `root` and report what it finds,
    /// sorted by file, then position.
    pub fn analyse(&self, root: &Path) -> Vec<Diagnostic> {
        let files = walk(root);
        let existing: FxHashSet<String> = files.iter().cloned().collect();
        let mut modules: Vec<Module> = files
            .par_iter()
            .filter(|rel| is_module(rel) && !self.ignore.matches(rel))
            .map(|rel| {
                let text = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
                let facts = facts::read(rel, &text, self.tooling.matches(rel));

                Module { rel: rel.clone(), facts, lines: LineIndex::new(&text), targets: Vec::new() }
            })
            .collect();
        let ids: FxHashMap<String, usize> = modules.iter().enumerate().map(|(id, module)| (module.rel.clone(), id)).collect();
        let manifests: Vec<Manifest> = files
            .iter()
            .filter(|rel| (*rel == "package.json" || rel.ends_with("/package.json")) && !self.ignore.matches(rel))
            .filter_map(|rel| Manifest::read(root, rel))
            .collect();
        let mut chains = Chains { manifests: &manifests, by_dir: FxHashMap::default() };
        let mut resolver = Resolver::new(root, &existing, &self.config.platforms);

        for module in &mut modules {
            module.targets = module.facts.imports.iter().map(|import| resolve(&mut resolver, &mut chains, &module.rel, &import.specifier)).collect();
        }

        let mut entries: Vec<usize> = modules.iter().enumerate().filter(|(_, module)| self.entry.matches(&module.rel)).map(|(id, _)| id).collect();

        for manifest in &manifests {
            for path in &manifest.entries {
                if let Target::Files(found) = resolver.files_at(path) {
                    entries.extend(found.iter().filter_map(|rel| ids.get(rel)));
                }
            }
        }

        let graph = Edges::new(&modules, &ids);
        let mut found = Vec::new();

        unused(&modules, &graph, &entries, &mut found);
        unresolved(&modules, &mut found);
        cycles(&modules, &graph, &mut found);
        self.dependencies(root, &files, &modules, &mut chains, &resolver, &mut found);

        self.judge(root, found)
    }

    fn dependencies(&self, root: &Path, files: &[String], modules: &[Module], chains: &mut Chains<'_>, resolver: &Resolver<'_>, found: &mut Vec<Found>) {
        let mut seen: Vec<FxHashSet<String>> = vec![FxHashSet::default(); chains.manifests.len()];
        let ambient: FxHashSet<&str> = modules.iter().flat_map(|module| module.facts.ambient.iter().map(String::as_str)).collect();

        // Stylesheets import packages, and tooling configuration names its
        // plugins and presets as strings.
        for rel in files.iter().filter(|rel| extension(rel) == "css" && !self.ignore.matches(rel)) {
            let text = std::fs::read_to_string(root.join(rel)).unwrap_or_default();

            for &at in &chains.of(parent(rel)) {
                seen[at].extend(style_packages(&text));
            }
        }

        for module in modules.iter().filter(|module| !module.facts.strings.is_empty()) {
            for &at in &chains.of(parent(&module.rel)) {
                seen[at].extend(module.facts.strings.iter().filter_map(|string| resolve::package_name(string)).map(str::to_owned));
            }
        }

        for module in modules {
            let chain = chains.of(parent(&module.rel));
            let production = !self.test.matches(&module.rel) && !self.tooling.matches(&module.rel);

            for (import, target) in module.facts.imports.iter().zip(&module.targets) {
                let name = match target {
                    Target::Package(name) => name.as_str(),
                    Target::Builtin => "node",
                    _ => continue,
                };

                for &at in &chain {
                    seen[at].insert(name.to_owned());
                }

                if matches!(target, Target::Builtin) || chain.iter().any(|&at| chains.manifests[at].name.as_deref() == Some(name)) {
                    continue;
                }

                let (line, column) = module.lines.line_col(import.span.start);
                let finding = |check, message| Found { check, file: module.rel.clone(), line, column, message };

                match chain.iter().find_map(|&at| chains.manifests[at].declares(name)) {
                    None if !ambient.contains(name) => {
                        found.push(finding("unlisted-dependency", format!("{name:?} is imported but not listed in package.json")));
                    }
                    Some(dependency) if dependency.section == Section::Dev && production && !import.type_only => {
                        found.push(finding("dev-dependency-in-production", format!("{name:?} is a devDependency imported from production code")));
                    }
                    _ => {}
                }
            }
        }

        for (path, config) in &resolver.configs {
            for &at in &chains.of(parent(path)) {
                seen[at].extend(config.packages.iter().cloned());
            }
        }

        for (at, manifest) in chains.manifests.iter().enumerate() {
            self.unused_dependencies(root, manifest, &seen[at], found);
        }
    }

    fn unused_dependencies(&self, root: &Path, manifest: &Manifest, seen: &FxHashSet<String>, found: &mut Vec<Found>) {
        let tokens: FxHashSet<&str> =
            manifest.scripts.iter().flat_map(|script| script.split(|c: char| c.is_whitespace() || ";&|()'\"=`".contains(c))).collect();
        let lines = LineIndex::new(&manifest.text);

        for dependency in &manifest.dependencies {
            let name = dependency.name.as_str();
            let used = dependency.section == Section::Peer
                || names_match(&self.config.ignore_dependencies, name)
                || seen.contains(name)
                || untyped(name).is_some_and(|runtime| seen.contains(&runtime))
                || tokens.contains(name)
                || Manifest::bins(root, &manifest.dir, name).iter().any(|bin| tokens.contains(bin.as_str()));

            if !used {
                let (line, column) = lines.line_col(dependency.offset);

                found.push(Found {
                    check: "unused-dependency",
                    file: manifest.rel.clone(),
                    line,
                    column,
                    message: format!("{name:?} in {} is never imported", dependency.section.key()),
                });
            }
        }
    }

    /// Apply severities and exemptions, and report each exact exemption path
    /// that names nothing.
    fn judge(&self, root: &Path, found: Vec<Found>) -> Vec<Diagnostic> {
        let mut diagnostics: Vec<Diagnostic> = found
            .into_iter()
            .filter_map(|finding| {
                let rule = format!("graph/{}", finding.check);
                let severity = match self.config.severity(finding.check) {
                    "off" => return None,
                    "warn" => Severity::Warning,
                    _ => Severity::Error,
                };
                let exempted = self.exempt.iter().any(|(exempt, matcher)| *exempt == rule && crate::exempt::matched(matcher, &finding.file));

                (!exempted).then_some(Diagnostic { rule, file: finding.file, line: finding.line, column: finding.column, message: finding.message, severity })
            })
            .collect();

        for entry in &self.config.exempt {
            for path in entry.exact_paths().filter(|path| !path.is_empty() && !root.join(path).exists()) {
                diagnostics.push(Diagnostic {
                    rule: "graph/exempt".into(),
                    file: path.to_owned(),
                    line: 0,
                    column: 0,
                    message: format!("exempt entry for {:?} names a path that does not exist", entry.rule),
                    severity: Severity::Error,
                });
            }
        }

        diagnostics.sort_by(|a, b| (&a.file, a.line, a.column, &a.rule).cmp(&(&b.file, b.line, b.column, &b.rule)));
        diagnostics
    }
}

fn unused(modules: &[Module], graph: &Edges, entries: &[usize], found: &mut Vec<Found>) {
    let reached = graph.reachable(entries);
    let usage = Usage::compute(modules, graph, entries);
    let entry: FxHashSet<usize> = entries.iter().copied().collect();
    let reads = EnumReads::compute(modules, graph);

    for (id, module) in modules.iter().enumerate() {
        if !reportable(&module.rel) {
            continue;
        }

        if !reached[id] {
            found.push(Found { check: "unused-file", file: module.rel.clone(), line: 0, column: 0, message: "file is not reachable from any entry".into() });
            continue;
        }

        if entry.contains(&id) || usage.all[id] {
            continue;
        }

        unused_members(module, id, &usage, &reads, found);

        for export in &module.facts.exports {
            // A re-export is judged where it is declared; an export its own
            // module uses is part of that module's surface.
            if export.from.is_some() || usage.names[id].contains(&export.name) || export.local.as_ref().is_some_and(|local| module.facts.used_locally(local)) {
                continue;
            }

            let (line, column) = module.lines.line_col(export.span.start);
            let (check, message) = if export.is_type {
                ("unused-type", format!("exported type {:?} is never imported", export.name))
            } else {
                ("unused-export", format!("export {:?} is never imported", export.name))
            };

            found.push(Found { check, file: module.rel.clone(), line, column, message });
        }
    }
}

/// Report the members of each enum in `module` that nothing reads. An
/// exported enum nothing imports is left to `unused-export`.
fn unused_members(module: &Module, id: usize, usage: &Usage, reads: &EnumReads, found: &mut Vec<Found>) {
    let facts = &module.facts;

    for (name, members) in &facts.enums {
        let mut exported = facts.exports.iter().filter(|export| export.from.is_none() && export.local.as_deref() == Some(name.as_str())).peekable();
        let is_exported = exported.peek().is_some();

        if is_exported && !facts.used_locally(name) && !exported.any(|export| usage.names[id].contains(&export.name)) {
            continue;
        }

        let read = match reads.0.get(&(id, name.clone())) {
            Some(Read::All) => continue,
            Some(Read::Members(read)) => Some(read),
            None => None,
        };

        for (member, span) in members.iter().filter(|(member, _)| read.is_none_or(|read| !read.contains(member))) {
            let (line, column) = module.lines.line_col(span.start);

            found.push(Found {
                check: "unused-enum-member",
                file: module.rel.clone(),
                line,
                column,
                message: format!("enum member \"{name}.{member}\" is never read"),
            });
        }
    }
}

/// What is read from an enum: every member, or some of them.
enum Read {
    All,
    Members(FxHashSet<String>),
}

/// Per declaring module and enum name: the members any module reads.
struct EnumReads(FxHashMap<(usize, String), Read>);

impl EnumReads {
    fn compute(modules: &[Module], graph: &Edges) -> Self {
        let mut reads = Self(FxHashMap::default());

        for (id, module) in modules.iter().enumerate() {
            for (name, _) in &module.facts.enums {
                reads.record((id, name.clone()), &module.facts, name);
            }

            for (local, (import, imported)) in &module.facts.bindings {
                for &target in &graph.targets[id][*import] {
                    for origin in origins(modules, graph, target, imported, 0) {
                        if modules[origin.0].facts.enums.iter().any(|(name, _)| *name == origin.1) {
                            reads.record(origin, &module.facts, local);
                        }
                    }
                }
            }
        }

        reads
    }

    /// Add what `facts` reads through its binding `local` to the enum at `at`.
    fn record(&mut self, at: (usize, String), facts: &facts::Facts, local: &str) {
        let entry = self.0.entry(at).or_insert_with(|| Read::Members(FxHashSet::default()));

        if facts.whole.contains(local) {
            *entry = Read::All;
        } else if let (Read::Members(read), Some(members)) = (entry, facts.members.get(local)) {
            read.extend(members.iter().cloned());
        }
    }
}

/// The modules and local bindings an export `name` of module `id` comes from,
/// through re-exports, `export *` and re-exported imports.
fn origins(modules: &[Module], graph: &Edges, id: usize, name: &str, depth: usize) -> Vec<(usize, String)> {
    if depth > 32 {
        return Vec::new();
    }

    let facts = &modules[id].facts;
    let follow =
        |import: usize, taken: &str| graph.targets[id][import].iter().flat_map(|&target| origins(modules, graph, target, taken, depth + 1)).collect::<Vec<_>>();
    let mut found = Vec::new();
    let mut named = false;

    for export in facts.exports.iter().filter(|export| export.name == name) {
        named = true;

        match (&export.from, &export.local) {
            (Some((import, Some(taken))), _) => found.extend(follow(*import, taken)),
            (None, Some(local)) => match facts.bindings.get(local) {
                Some((import, imported)) => found.extend(follow(*import, imported)),
                None => found.push((id, local.clone())),
            },
            _ => {}
        }
    }

    if !named && name != "default" {
        for &star in &facts.stars {
            found.extend(follow(star, name));
        }
    }

    found
}

fn resolve(resolver: &mut Resolver<'_>, chains: &mut Chains<'_>, from: &str, specifier: &str) -> Target {
    if !specifier.starts_with('#') {
        return resolver.resolve(from, specifier);
    }

    let chain = chains.of(parent(from));

    chain.iter().find_map(|&at| chains.manifests[at].subpath(specifier)).map_or(Target::Unresolved, |path| resolver.files_at(&path))
}

fn unresolved(modules: &[Module], found: &mut Vec<Found>) {
    for module in modules.iter().filter(|module| !is_declaration(&module.rel)) {
        for (import, target) in module.facts.imports.iter().zip(&module.targets) {
            if *target == Target::Unresolved {
                let (line, column) = module.lines.line_col(import.span.start);

                found.push(Found {
                    check: "unresolved-import",
                    file: module.rel.clone(),
                    line,
                    column,
                    message: format!("cannot resolve {:?}", import.specifier),
                });
            }
        }
    }
}

fn cycles(modules: &[Module], graph: &Edges, found: &mut Vec<Found>) {
    let reexports = cycles::components(&graph.reexport);
    let runtime = cycles::components(&graph.runtime);
    let report = |edges: &[Vec<usize>], component: &[usize], check: &'static str, label: &str, found: &mut Vec<Found>| {
        let start = component[0];
        let path = cycles::shortest(edges, component, start);
        let next = path.get(1).copied().unwrap_or(start);
        let module = &modules[start];
        let span = module
            .facts
            .imports
            .iter()
            .zip(&module.targets)
            .find(|(_, target)| matches!(target, Target::Files(files) if files.iter().any(|rel| *rel == modules[next].rel)))
            .map_or(0, |(import, _)| import.span.start);
        let (line, column) = module.lines.line_col(span);
        let names: Vec<&str> = path.iter().chain([&start]).map(|&id| modules[id].rel.as_str()).collect();

        found.push(Found { check, file: module.rel.clone(), line, column, message: format!("{label}: {}", names.join(" → ")) });
    };

    for component in &reexports {
        report(&graph.reexport, component, "re-export-cycle", "re-export cycle", found);
    }

    for component in runtime.iter().filter(|component| !reexports.contains(component)) {
        report(&graph.runtime, component, "circular-dependency", "circular dependency", found);
    }
}

/// The edges between modules.
struct Edges {
    /// Every import.
    all: Vec<Vec<usize>>,
    /// Imports that run when the importer loads: not type-only, not dynamic.
    runtime: Vec<Vec<usize>>,
    /// `export ... from` imports.
    reexport: Vec<Vec<usize>>,
    /// Per module, per import: the modules it leads to.
    targets: Vec<Vec<Vec<usize>>>,
}

impl Edges {
    fn new(modules: &[Module], ids: &FxHashMap<String, usize>) -> Self {
        let mut edges = Self { all: Vec::new(), runtime: Vec::new(), reexport: Vec::new(), targets: Vec::new() };

        for module in modules {
            let mut all = Vec::new();
            let mut runtime = Vec::new();
            let mut reexport = Vec::new();
            let mut per_import = Vec::new();

            for (import, target) in module.facts.imports.iter().zip(&module.targets) {
                let to: Vec<usize> = match target {
                    Target::Files(files) => files.iter().filter_map(|rel| ids.get(rel).copied()).collect(),
                    _ => Vec::new(),
                };

                all.extend(&to);

                if import.kind == Kind::ReExport {
                    reexport.extend(&to);
                }
                if import.kind != Kind::Dynamic && !import.type_only {
                    runtime.extend(&to);
                }

                per_import.push(to);
            }

            for list in [&mut all, &mut runtime, &mut reexport] {
                list.sort_unstable();
                list.dedup();
            }

            edges.all.push(all);
            edges.runtime.push(runtime);
            edges.reexport.push(reexport);
            edges.targets.push(per_import);
        }

        edges
    }

    fn reachable(&self, entries: &[usize]) -> Vec<bool> {
        let mut reached = vec![false; self.all.len()];
        let mut stack: Vec<usize> = entries.to_vec();

        while let Some(id) = stack.pop() {
            if !std::mem::replace(&mut reached[id], true) {
                stack.extend(self.all[id].iter().filter(|&&next| !reached[next]));
            }
        }

        reached
    }
}

/// Which exports some module imports, following re-exports.
struct Usage {
    all: Vec<bool>,
    names: Vec<FxHashSet<String>>,
}

enum Request {
    All,
    Name(String),
}

impl Usage {
    fn compute(modules: &[Module], graph: &Edges, entries: &[usize]) -> Self {
        let mut usage = Self { all: vec![false; modules.len()], names: vec![FxHashSet::default(); modules.len()] };
        let mut work: Vec<(usize, Request)> = entries.iter().map(|&id| (id, Request::All)).collect();

        for (id, module) in modules.iter().enumerate() {
            for (import, targets) in module.facts.imports.iter().zip(&graph.targets[id]) {
                if import.kind == Kind::ReExport {
                    continue;
                }

                for &target in targets {
                    match &import.uses {
                        Uses::Nothing => {}
                        Uses::All => work.push((target, Request::All)),
                        Uses::Names(names) => work.extend(names.iter().map(|name| (target, Request::Name(name.clone())))),
                    }
                }
            }
        }

        while let Some((id, request)) = work.pop() {
            usage.request(modules, graph, id, request, &mut work);
        }

        usage
    }

    fn request(&mut self, modules: &[Module], graph: &Edges, id: usize, request: Request, work: &mut Vec<(usize, Request)>) {
        if self.all[id] {
            return;
        }

        let facts = &modules[id].facts;
        let forward = |from: usize, taken: Option<&String>, work: &mut Vec<(usize, Request)>| {
            for &target in &graph.targets[id][from] {
                work.push((target, taken.map_or(Request::All, |name| Request::Name(name.clone()))));
            }
        };

        match request {
            Request::All => {
                self.all[id] = true;

                for export in &facts.exports {
                    if let Some((from, taken)) = &export.from {
                        forward(*from, taken.as_ref(), work);
                    }
                }

                for &star in &facts.stars {
                    forward(star, None, work);
                }
            }
            Request::Name(name) => {
                if !self.names[id].insert(name.clone()) {
                    return;
                }

                let mut named = false;

                for export in facts.exports.iter().filter(|export| export.name == name) {
                    named = true;

                    if let Some((from, taken)) = &export.from {
                        forward(*from, taken.as_ref(), work);
                    }
                }

                if !named && name != "default" {
                    for &star in &facts.stars {
                        for &target in &graph.targets[id][star] {
                            work.push((target, Request::Name(name.clone())));
                        }
                    }
                }
            }
        }
    }
}

/// The `package.json` files that apply to each directory, nearest first.
struct Chains<'m> {
    manifests: &'m [Manifest],
    by_dir: FxHashMap<String, Vec<usize>>,
}

impl Chains<'_> {
    fn of(&mut self, dir: &str) -> Vec<usize> {
        if let Some(chain) = self.by_dir.get(dir) {
            return chain.clone();
        }

        let mut chain: Vec<usize> = self.manifests.iter().position(|manifest| manifest.dir == dir).into_iter().collect();

        if !dir.is_empty() {
            chain.extend(self.of(parent(dir)));
        }

        self.by_dir.insert(dir.to_owned(), chain.clone());
        chain
    }
}

/// The packages a stylesheet names in `@import` and `@plugin` rules.
fn style_packages(text: &str) -> impl Iterator<Item = String> + '_ {
    ["@import", "@plugin"].into_iter().flat_map(move |rule| text.match_indices(rule)).filter_map(move |(at, rule)| {
        let rest = text[at + rule.len()..].trim_start();
        let rest = rest.strip_prefix("url(").map_or(rest, str::trim_start);
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let specifier = rest[1..].split(quote).next()?;

        resolve::package_name(specifier).filter(|_| !specifier.contains(':')).map(str::to_owned)
    })
}

/// The runtime package an `@types/` package describes: `react` for
/// `@types/react`, `@scope/name` for `@types/scope__name`.
fn untyped(name: &str) -> Option<String> {
    let bare = name.strip_prefix("@types/")?;

    Some(bare.split_once("__").map_or_else(|| bare.to_owned(), |(scope, rest)| format!("@{scope}/{rest}")))
}

/// Every file under `root` that `.gitignore` and `.ignore` keep, except
/// `.git` and `node_modules`, sorted.
fn walk(root: &Path) -> Vec<String> {
    let mut files: Vec<String> = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_global(false)
        .require_git(false)
        .filter_entry(|entry| !matches!(entry.file_name().to_str(), Some(".git" | "node_modules")))
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.path().strip_prefix(root).ok().map(|rel| rel.to_string_lossy().replace('\\', "/")))
        .collect();

    files.sort_unstable();
    files
}

const SCRIPTS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

fn extension(rel: &str) -> &str {
    rel.rsplit_once('.').map_or("", |(_, extension)| extension)
}

/// A file the graph reads: a script, a declaration file, or MDX.
fn is_module(rel: &str) -> bool {
    SCRIPTS.contains(&extension(rel)) || extension(rel) == "mdx"
}

fn is_declaration(rel: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"].iter().any(|extension| rel.ends_with(extension))
}

/// A file the graph reports as unused or as exporting unused names: an
/// authored script, not a declaration file or MDX.
fn reportable(rel: &str) -> bool {
    SCRIPTS.contains(&extension(rel)) && !is_declaration(rel)
}
