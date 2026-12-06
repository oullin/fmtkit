//! Opt-in, single-file TypeScript boundary policies ported from oc.

mod layers;
mod options;
mod pathglob;
mod restricted_calls;
mod shared;

use oxc_span::Span;

use super::{Context, Factory, Rule};
pub(super) use options::Paths;
use options::{Options, admits, matches};
use shared::Facts;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    ExportedClassCount,
    BarrelOnly,
    RestrictedCalls,
    RelativeModule,
    ReservedInternalName,
    DynamicPropertyAccess,
    ExplicitAny,
    RuntimeTypeof,
    ZodInfer,
    NullableUnion,
    ReservedSpecifier,
    ContractsSegment,
    RouteLiteral,
    SourceRoot,
}

/// Whether the boundary rules check this repository-relative path: an
/// authored `.ts` or `.tsx` file, not a `.d.ts` declaration.
pub fn authored(rel: &str) -> bool {
    rel.rsplit_once('.').is_some_and(|(_, extension)| matches!(extension, "ts" | "tsx")) && !rel.ends_with(".d.ts")
}

pub const RULES: &[(&str, Factory)] = &[
    ("boundaries/exported-class-count", |options| build(Kind::ExportedClassCount, options)),
    ("boundaries/barrel-only", |options| build(Kind::BarrelOnly, options)),
    (restricted_calls::NAME, |options| build(Kind::RestrictedCalls, options)),
    ("boundaries/relative-module", |options| build(Kind::RelativeModule, options)),
    ("boundaries/reserved-internal-name", |options| build(Kind::ReservedInternalName, options)),
    ("boundaries/dynamic-property-access", |options| build(Kind::DynamicPropertyAccess, options)),
    ("boundaries/explicit-any", |options| build(Kind::ExplicitAny, options)),
    ("boundaries/runtime-typeof", |options| build(Kind::RuntimeTypeof, options)),
    ("boundaries/zod-infer", |options| build(Kind::ZodInfer, options)),
    ("boundaries/nullable-union", |options| build(Kind::NullableUnion, options)),
    ("boundaries/reserved-specifier", |options| build(Kind::ReservedSpecifier, options)),
    ("boundaries/contracts-segment", |options| build(Kind::ContractsSegment, options)),
    ("boundaries/route-literal", |options| build(Kind::RouteLiteral, options)),
    ("boundaries/source-root", |options| build(Kind::SourceRoot, options)),
    (layers::NAME, layers::build),
];

const CONTRACTS: &str = "a contracts segment may import only contracts and its allowed modules";
const ROUTES: &str = "route path string literals are forbidden; reference the route table";

fn build(kind: Kind, options: &[serde_json::Value]) -> Result<Box<dyn Rule>, String> {
    if kind == Kind::RestrictedCalls {
        return restricted_calls::build(options);
    }
    Ok(Box::new(Boundary { kind, options: Options::parse(options, kind)? }))
}

struct Boundary {
    kind: Kind,
    options: Options,
}

impl Rule for Boundary {
    fn name(&self) -> &'static str {
        RULES[self.kind as usize].0
    }

    fn run_once(&self, ctx: &mut Context<'_, '_>) {
        if self.options.exempt.matches(ctx.rel) || !authored(ctx.rel) {
            return;
        }

        // A path rule needs no syntax facts.
        if self.kind == Kind::SourceRoot {
            if let Some(message) = self.outside_roots(ctx.rel) {
                ctx.report(Span::new(0, 0), message);
            }
            return;
        }

        let facts = ctx.shared(Facts::new);

        match self.kind {
            Kind::ExportedClassCount if !ctx.rel.ends_with("/index.ts") && facts.exported_classes.len() > 1 => ctx.report(
                facts.exported_classes[1],
                format!("{} exports {} classes; one exported class per file is permitted", ctx.rel, facts.exported_classes.len()),
            ),
            Kind::BarrelOnly if ctx.rel.ends_with("/index.ts") => {
                if let Some(span) = facts.non_barrel {
                    ctx.report(span, "index.ts barrels may contain only import and export statements");
                }
            }
            Kind::RelativeModule => {
                for (span, specifier) in &facts.specifiers {
                    if specifier.starts_with("./") || specifier.starts_with("../") {
                        ctx.report(*span, format!("relative module specifier is forbidden: {specifier}"));
                    }
                }
            }
            Kind::ReservedInternalName => {
                // The extractor first selects identifiers using JavaScript's
                // full lowercase mapping; Go then compares simple lowercase.
                let names: Vec<_> = self.options.names.iter().map(|name| name.to_lowercase()).collect();
                let identifiers: Vec<_> = facts
                    .identifiers
                    .iter()
                    .filter_map(|(span, identifier)| {
                        let lower = identifier.to_lowercase();
                        names.iter().any(|name| lower.contains(name)).then(|| (*span, shared::simple_lowercase(identifier)))
                    })
                    .collect();
                let file = shared::simple_lowercase(ctx.rel);

                for name in &self.options.names {
                    let lower = shared::simple_lowercase(name);

                    if file.contains(&lower) {
                        ctx.report(Span::new(0, 0), format!("internal file names must omit {name}"));
                    }
                    for (span, identifier) in &identifiers {
                        if identifier.contains(&lower) {
                            ctx.report(*span, format!("internal identifiers must omit {name}"));
                        }
                    }
                }
            }
            Kind::DynamicPropertyAccess => report(ctx, &facts.reflect_calls, "dynamic property access is forbidden; parse a zod DTO"),
            Kind::ExplicitAny => report(ctx, &facts.anys, "explicit any is forbidden; use a precise type or parse boundary input from unknown"),
            Kind::RuntimeTypeof => report(ctx, &facts.typeofs, "runtime typeof validation is forbidden; parse untrusted data with a zod DTO"),
            Kind::ZodInfer => {
                report(ctx, &facts.zod_helpers, "z.infer, z.input, and z.output are forbidden; write the boundary type explicitly");
                report(ctx, &facts.infer_imports, "type-only infer imports are forbidden; write the boundary type explicitly");
            }
            Kind::NullableUnion => report(ctx, &facts.nullish_unions, "null and undefined unions are forbidden; use the repository nullable types"),
            Kind::ReservedSpecifier => {
                for rule in &self.options.rules {
                    if rule.allow.matches(ctx.rel) {
                        continue;
                    }
                    for (span, specifier) in &facts.specifiers {
                        if matches(&rule.match_modules, specifier) && !matches(&rule.except, specifier) {
                            ctx.report_named(*span, &rule.name, &rule.message);
                        }
                    }
                }
            }
            Kind::ContractsSegment if self.options.segments.matches(ctx.rel) => {
                let test = is_test(ctx.rel);
                let message = self.options.message.as_deref().unwrap_or(CONTRACTS);

                for (span, specifier) in &facts.specifiers {
                    let allowed = names_contracts(specifier) || admits(&self.options.modules, specifier) || (test && admits(&self.options.tests, specifier));

                    if !allowed {
                        ctx.report(*span, message);
                    }
                }
            }
            Kind::RouteLiteral => {
                let message = self.options.message.as_deref().unwrap_or(ROUTES);

                for (span, text) in &facts.strings {
                    if self
                        .options
                        .prefixes
                        .iter()
                        .any(|prefix| text.strip_prefix(prefix.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
                    {
                        ctx.report(*span, message);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Boundary {
    /// The finding for a file that sits in a configured package but outside
    /// that package's source folders. The longest matching package wins, so
    /// a package nested in another is judged by its own folders.
    fn outside_roots(&self, rel: &str) -> Option<String> {
        let segments: Vec<_> = rel.split('/').collect();
        let package = (1..segments.len()).rev().find(|&depth| self.options.packages.matches(&segments[..depth].join("/")))?;

        if self.options.roots.iter().any(|root| root == segments[package]) {
            return None;
        }

        Some(format!("{rel} is outside the source folders of package {}: {}", segments[..package].join("/"), self.options.roots.join(", ")))
    }
}

/// A module specifier with a `contracts` path segment, such as
/// `@scope/name/contracts`, `#name/feature/contracts/wire` or `#contracts`.
fn names_contracts(specifier: &str) -> bool {
    specifier.split('/').any(|segment| segment.trim_start_matches(['#', '@']) == "contracts")
}

fn is_test(rel: &str) -> bool {
    rel.ends_with(".test.ts") || rel.ends_with(".test.tsx")
}

fn report(ctx: &mut Context<'_, '_>, sites: &[Span], message: &str) {
    for span in sites {
        ctx.report(*span, message);
    }
}
