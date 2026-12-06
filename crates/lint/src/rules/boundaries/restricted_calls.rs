//! Path-scoped call and module restrictions.

use std::borrow::Cow;

use oxc_ast::AstKind;
use oxc_ast::ast::{Expression, IdentifierReference};
use oxc_semantic::Semantic;
use serde_json::{Map, Value};

use super::options::{Paths, matches, names, required};
use super::shared::Facts;
use crate::rules::{Context, Rule};

pub(super) const NAME: &str = "boundaries/restricted-calls";

struct RestrictedCalls {
    rules: Vec<Entry>,
    exempt: Paths,
}

struct Entry {
    name: String,
    files: Paths,
    calls: Option<Paths>,
    members: Option<Paths>,
    imports: Option<Modules>,
    except: Option<Modules>,
    message: String,
}

struct Modules {
    names: Vec<String>,
    globs: Paths,
}

enum ImportPath<'a> {
    Module(Cow<'a, str>),
    Relative { specifier: String, repository: String },
}

enum Callee<'a> {
    Identifier { local: &'a str, imported: Option<&'a str> },
    Member(&'a str),
}

pub(super) fn build(values: &[Value]) -> Result<Box<dyn Rule>, String> {
    let [Value::Object(options)] = values else { return Err("expected one options object".into()) };
    check_keys(options, &["rules", "exempt"])?;
    let exempt = paths(options, "exempt")?.unwrap_or_default();
    let entries = options.get("rules").and_then(Value::as_array).filter(|entries| !entries.is_empty()).ok_or("rules must be a non-empty array of objects")?;
    let mut rules: Vec<Entry> = Vec::new();

    for value in entries {
        let entry = Entry::parse(value.as_object().ok_or("rules must be an array of objects")?)?;
        if rules.iter().any(|rule| rule.name == entry.name) {
            return Err(format!("{:?} is named twice", entry.name));
        }
        rules.push(entry);
    }

    Ok(Box::new(RestrictedCalls { rules, exempt }))
}

impl Entry {
    fn parse(options: &Map<String, Value>) -> Result<Self, String> {
        check_keys(options, &["name", "files", "calls", "members", "imports", "except", "message"])?;

        Ok(Self {
            name: required(options, "name")?,
            files: paths(options, "files")?.ok_or("files must contain at least one glob")?,
            calls: paths(options, "calls")?,
            members: paths(options, "members")?,
            imports: Modules::parse(options, "imports")?,
            except: Modules::parse(options, "except")?,
            message: required(options, "message")?,
        })
    }

    fn restricts_call(&self, callee: &Callee<'_>) -> bool {
        match callee {
            Callee::Identifier { local, imported } => {
                self.calls.as_ref().is_some_and(|calls| calls.matches(local) || imported.is_some_and(|name| calls.matches(name)))
            }
            Callee::Member(name) => {
                self.calls.as_ref().is_some_and(|calls| calls.matches(name)) || self.members.as_ref().is_some_and(|members| members.matches(name))
            }
        }
    }

    fn restricts_import(&self, path: &ImportPath<'_>) -> bool {
        self.imports.as_ref().is_some_and(|modules| modules.contains(path)) && self.except.as_ref().is_none_or(|exceptions| !exceptions.contains(path))
    }
}

impl Modules {
    fn parse(options: &Map<String, Value>, key: &str) -> Result<Option<Self>, String> {
        let patterns = entries(options, key)?;
        if patterns.is_empty() {
            return Ok(None);
        }

        let (globs, names) = patterns.into_iter().partition::<Vec<_>, _>(|pattern| pattern.contains(['*', '?', '[', '\\']));
        Ok(Some(Self { names, globs: Paths::parse(key, &globs)? }))
    }

    fn contains(&self, path: &ImportPath<'_>) -> bool {
        let matches_path = |path| matches(&self.names, path) || self.globs.matches(path);
        match path {
            ImportPath::Module(specifier) => matches_path(specifier),
            ImportPath::Relative { specifier, repository } => matches_path(specifier) || matches_path(repository),
        }
    }
}

impl<'a> ImportPath<'a> {
    fn new(file: &str, specifier: &'a str) -> Self {
        if matches!(specifier, "." | "..") || specifier.starts_with("./") || specifier.starts_with("../") {
            let parent: Vec<_> = file.rsplit_once('/').map_or("", |(parent, _)| parent).split('/').filter(|part| !part.is_empty()).collect();
            if let Some(segments) = normalise(parent.clone(), specifier) {
                let shared = parent.iter().zip(&segments).take_while(|(left, right)| left == right).count();
                let tail = segments[shared..].join("/");
                let relative = if shared == parent.len() { format!("./{tail}") } else { format!("{}{tail}", "../".repeat(parent.len() - shared)) };

                return Self::Relative { specifier: relative.trim_end_matches('/').to_owned(), repository: format!("/{}", segments.join("/")) };
            }
        }
        if let Some(alias) = specifier.strip_prefix("@/")
            && alias.split('/').any(|part| matches!(part, "." | ".."))
            && let Some(segments) = normalise(Vec::new(), alias)
        {
            return Self::Module(Cow::Owned(format!("@/{}", segments.join("/"))));
        }
        Self::Module(Cow::Borrowed(specifier))
    }
}

fn normalise<'a>(mut segments: Vec<&'a str>, path: &'a str) -> Option<Vec<&'a str>> {
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    Some(segments)
}

impl<'a> Callee<'a> {
    fn from_expression(callee: &Expression<'a>, semantic: &Semantic<'a>) -> Option<Self> {
        if let Expression::Identifier(identifier) = callee.get_inner_expression() {
            return Some(Self::Identifier { local: identifier.name.as_str(), imported: imported_name(identifier, semantic) });
        }

        let name = callee.get_member_expr()?.static_property_name()?.as_str()?;
        Some(Self::Member(name))
    }
}

fn imported_name<'a>(identifier: &IdentifierReference<'a>, semantic: &Semantic<'a>) -> Option<&'a str> {
    let symbol = semantic.scoping().get_reference(identifier.reference_id.get()?).symbol_id()?;
    let AstKind::ImportSpecifier(specifier) = semantic.symbol_declaration(symbol).kind() else { return None };

    Some(specifier.imported.name().as_str())
}

impl Rule for RestrictedCalls {
    fn name(&self) -> &'static str {
        NAME
    }

    fn handles(&self) -> Option<&'static [oxc_ast::AstType]> {
        Some(&[])
    }

    fn run_once(&self, ctx: &mut Context<'_, '_>) {
        if self.exempt.matches(ctx.rel) {
            return;
        }
        let entries: Vec<_> = self.rules.iter().filter(|entry| entry.files.matches(ctx.rel)).collect();

        if entries.iter().any(|entry| entry.calls.is_some() || entry.members.is_some()) {
            for node in ctx.semantic.nodes().iter() {
                if let AstKind::CallExpression(call) = node.kind()
                    && let Some(callee) = Callee::from_expression(&call.callee, ctx.semantic)
                {
                    for entry in entries.iter().filter(|entry| entry.restricts_call(&callee)) {
                        ctx.report_named(call.span, &entry.name, &entry.message);
                    }
                }
            }
        }
        if entries.iter().any(|entry| entry.imports.is_some()) {
            for (span, specifier) in &ctx.shared(Facts::new).specifiers {
                let path = ImportPath::new(ctx.rel, specifier);
                for entry in entries.iter().filter(|entry| entry.restricts_import(&path)) {
                    ctx.report_named(*span, &entry.name, &entry.message);
                }
            }
        }
    }
}

fn check_keys(options: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    if let Some(key) = options.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown option {key:?}"));
    }
    Ok(())
}

fn entries(options: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    options.get(key).map_or_else(|| Ok(Vec::new()), |value| names(key, value))
}

fn paths(options: &Map<String, Value>, key: &str) -> Result<Option<Paths>, String> {
    let patterns = entries(options, key)?;
    if patterns.is_empty() {
        return Ok(None);
    }
    Paths::parse(key, &patterns).map(Some)
}
