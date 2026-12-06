//! Classifies module paths and enforces the configured dependency directions.

use std::collections::BTreeMap;

use oxc_span::Span;
use serde_json::{Map, Value};

use super::options::{Paths, names, required};
use super::shared::Facts;
use crate::rules::{Context, Rule};

pub(super) const NAME: &str = "boundaries/layers";

struct Layers {
    elements: Vec<Element>,
    categories: BTreeMap<String, Paths>,
    policies: Vec<Policy>,
    aliases: Vec<(String, String)>,
    include: Paths,
    exempt: Paths,
    message: Option<String>,
}

struct Element {
    name: String,
    paths: Paths,
    capture: Option<usize>,
}

#[derive(Clone, Copy)]
struct Layer<'a> {
    name: &'a str,
    feature: Option<&'a str>,
}

impl std::fmt::Display for Layer<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name)?;
        if let Some(feature) = self.feature {
            write!(formatter, " {feature:?}")?;
        }
        Ok(())
    }
}

struct Policy {
    from: Vec<String>,
    to: Vec<String>,
    category: Option<String>,
    features: Option<Vec<String>>,
    type_only: Option<bool>,
}

pub(super) fn build(values: &[Value]) -> Result<Box<dyn Rule>, String> {
    let [Value::Object(options)] = values else { return Err("expected one options object".into()) };
    check_keys(options, &["elements", "categories", "policies", "aliases", "default", "include", "exempt", "message"])?;
    if options.get("default").is_some_and(|value| value.as_str() != Some("disallow")) {
        return Err("default must be \"disallow\"".into());
    }

    let mut elements: Vec<Element> = Vec::new();
    for element in objects(options, "elements")? {
        let element = Element::parse(element)?;
        if elements.iter().any(|existing| existing.name == element.name) {
            return Err(format!("element {:?} is named twice", element.name));
        }
        elements.push(element);
    }
    if elements.is_empty() {
        return Err("elements must contain at least one element".into());
    }

    let categories = table(options, "categories")?
        .map(|(name, pattern)| Ok((name.clone(), Paths::parse("categories", &[pattern.to_owned()])?)))
        .collect::<Result<BTreeMap<_, _>, String>>()?;
    let policies = objects(options, "policies")?.map(|policy| Policy::parse(policy, &elements, &categories)).collect::<Result<_, _>>()?;
    let mut aliases = table(options, "aliases")?
        .map(|(prefix, path)| {
            if !prefix.ends_with('/') || !path.ends_with('/') || path.starts_with('/') || prefix.starts_with(['.', '/']) {
                return Err("aliases must map bare prefixes ending in / to repository-relative directories ending in /".into());
            }
            Ok((prefix.clone(), path.to_owned()))
        })
        .collect::<Result<Vec<_>, String>>()?;
    aliases.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));

    let include = options.get("include").map_or_else(|| Ok(vec!["src/**".into()]), |value| names("include", value))?;
    Ok(Box::new(Layers {
        elements,
        categories,
        policies,
        aliases,
        include: Paths::parse("include", &include)?,
        exempt: paths(options, "exempt")?,
        message: options.get("message").map(|_| required(options, "message")).transpose()?,
    }))
}

impl Element {
    fn parse(options: &Map<String, Value>) -> Result<Self, String> {
        check_keys(options, &["name", "pattern"])?;
        let name = required(options, "name")?;
        let pattern = required(options, "pattern")?;
        let mut capture = None;
        let mut recursive = false;

        for (index, segment) in pattern.split('/').enumerate() {
            if segment == "{feature}" {
                if capture.is_some() || recursive {
                    return Err("{feature} must occur once, before any ** segment".into());
                }
                capture = Some(index);
            } else if segment.contains("{feature}") {
                return Err("{feature} must occupy a whole path segment".into());
            }
            recursive |= segment == "**";
        }

        if pattern.starts_with(['!', '/']) || pattern.ends_with('/') {
            return Err("element patterns must be positive repository-relative paths without a trailing slash".into());
        }
        let paths = Paths::parse("elements", &[format!("{}/**", pattern.replace("{feature}", "*"))])?;
        Ok(Self { name, paths, capture })
    }
}

impl Policy {
    fn parse(options: &Map<String, Value>, elements: &[Element], categories: &BTreeMap<String, Paths>) -> Result<Self, String> {
        check_keys(options, &["from", "to", "category", "features", "kind"])?;

        let from = layers(options, "from", elements)?;
        let to = layers(options, "to", elements)?;
        let category = options.get("category").map(|_| required(options, "category")).transpose()?;
        if let Some(category) = &category
            && !categories.contains_key(category)
        {
            return Err(format!("unknown category {category:?}"));
        }

        let features = options.get("features").map(|value| names("features", value)).transpose()?;
        let type_only = match options.get("kind").and_then(Value::as_str) {
            Some("type-only") => Some(true),
            Some("runtime") => Some(false),
            None if !options.contains_key("kind") => None,
            _ => return Err("kind must be \"type-only\" or \"runtime\"".into()),
        };

        Ok(Self { from, to, category, features, type_only })
    }

    fn permits(&self, from: Layer<'_>, to: Layer<'_>, type_only: bool) -> bool {
        self.from.iter().any(|name| name == from.name)
            && self.to.iter().any(|name| name == to.name)
            && self.type_only.is_none_or(|kind| kind == type_only)
            && match (&self.features, from.feature, to.feature) {
                (Some(features), _, Some(target)) => features.iter().any(|feature| feature == target),
                (None, Some(_), Some(_)) | (Some(_), _, None) => false,
                (None, _, _) => true,
            }
    }
}

impl Layers {
    fn classify<'a>(&'a self, path: &'a str) -> Option<Layer<'a>> {
        let element = self.elements.iter().find(|element| element.paths.matches(path))?;
        let feature = element.capture.and_then(|index| path.split('/').nth(index));
        Some(Layer { name: &element.name, feature })
    }

    fn target(&self, parent: &str, specifier: &str) -> Option<String> {
        let (base, path) = if matches!(specifier, "." | "..") || specifier.starts_with("./") || specifier.starts_with("../") {
            (parent, specifier)
        } else {
            self.aliases.iter().find_map(|(prefix, path)| Some((path.as_str(), specifier.strip_prefix(prefix)?)))?
        };

        let mut normal = Vec::new();
        for segment in base.split('/').chain(path.split('/')) {
            match segment {
                "" | "." => {}
                ".." => {
                    normal.pop()?;
                }
                segment => normal.push(segment),
            }
        }
        Some(normal.join("/"))
    }

    fn category_matches(&self, category: &str, target: &str) -> bool {
        let paths = &self.categories[category];
        paths.matches(target)
            || (!target.rsplit('/').next().is_some_and(|name| name.contains('.'))
                && [".ts", ".tsx"].iter().any(|extension| paths.matches(&format!("{target}{extension}"))))
    }

    fn allows(&self, from: Layer<'_>, to: Layer<'_>, target: &str, type_only: bool) -> bool {
        (from.name == to.name && from.feature.is_some() && from.feature == to.feature)
            || self
                .policies
                .iter()
                .any(|policy| policy.permits(from, to, type_only) && policy.category.as_deref().is_none_or(|category| self.category_matches(category, target)))
    }
}

impl Rule for Layers {
    fn name(&self) -> &'static str {
        NAME
    }

    fn handles(&self) -> Option<&'static [oxc_ast::AstType]> {
        Some(&[])
    }

    fn run_once(&self, ctx: &mut Context<'_, '_>) {
        if !super::authored(ctx.rel) || !self.include.matches(ctx.rel) || self.exempt.matches(ctx.rel) {
            return;
        }
        let parent = ctx.rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        let Some(from) = self.classify(parent) else {
            ctx.report(Span::new(0, 0), self.message.clone().unwrap_or_else(|| format!("{} matches no configured layer", ctx.rel)));
            return;
        };

        let facts = ctx.shared(Facts::new);

        for (span, specifier) in &facts.specifiers {
            let Some(target) = self.target(parent, specifier) else { continue };
            let type_only = facts.type_only_specifiers.contains(span);
            let message = match self.classify(&target) {
                Some(to) if !self.allows(from, to, &target, type_only) => format!("{from} may not import {to}"),
                None if self.include.matches(&target) => format!("{from} may not import {target:?}: target matches no configured layer"),
                _ => continue,
            };
            ctx.report(*span, self.message.as_deref().unwrap_or(&message));
        }
    }
}

fn check_keys(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown option {key:?}"));
    }
    Ok(())
}

fn objects<'a>(object: &'a Map<String, Value>, key: &'a str) -> Result<impl Iterator<Item = &'a Map<String, Value>>, String> {
    let Some(value) = object.get(key) else { return Ok(Vec::new().into_iter()) };
    value
        .as_array()
        .ok_or_else(|| format!("{key} must be an array of objects"))?
        .iter()
        .map(|value| value.as_object().ok_or_else(|| format!("{key} must be an array of objects")))
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_iter)
}

fn table<'a>(object: &'a Map<String, Value>, key: &str) -> Result<impl Iterator<Item = (&'a String, &'a str)>, String> {
    let table = object.get(key).map(|value| value.as_object().ok_or_else(|| format!("{key} must be a table"))).transpose()?;
    table
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let value = value.as_str().filter(|value| !value.trim().is_empty() && !name.trim().is_empty());
            value.map(|value| (name, value)).ok_or_else(|| format!("{key} must map non-blank names to non-blank strings"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_iter)
}

fn layers(object: &Map<String, Value>, key: &str, elements: &[Element]) -> Result<Vec<String>, String> {
    let selected = match object.get(key) {
        Some(Value::String(_)) => vec![required(object, key)?],
        Some(value) => names(key, value)?,
        None => Vec::new(),
    };
    if selected.is_empty() {
        return Err(format!("{key} must name at least one element"));
    }
    if let Some(name) = selected.iter().find(|name| !elements.iter().any(|element| element.name == **name)) {
        return Err(format!("{key}: unknown element {name:?}"));
    }
    Ok(selected)
}

fn paths(options: &Map<String, Value>, key: &str) -> Result<Paths, String> {
    options.get(key).map_or_else(|| Ok(Paths::default()), |value| Paths::parse(key, &names(key, value)?))
}
