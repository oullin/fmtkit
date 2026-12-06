//! fmtkit's native rules and the small framework they share.
//!
//! A rule sees every AST node once through [`Rule::run`], and the whole file
//! once through [`Rule::run_once`]. All enabled rules share one walk over one
//! semantic model, built once per file alongside oxc_linter's.

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::rc::Rc;

use oxc_ast::AstType;
use oxc_semantic::{AstNode, Semantic};
use oxc_span::Span;
use rustc_hash::FxHashMap;

use fmtkit_core::Edit;

pub mod anti_slop;
pub mod anti_slop_effect;
pub mod anti_slop_martinfowler;
pub mod boundaries;
pub mod naming;
pub mod nkzw;
pub mod no_only_tests;
pub mod observability;
pub mod perf;
pub mod perfectionist;
pub mod quality;
pub mod react_native;

/// One piece of a structured replacement across a source range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixPiece {
    /// Verbatim slice `source[start..end]` from the original text.
    Copy(u32, u32),
    /// Literal replacement text.
    Literal(String),
}

/// A safe native fix: either explicit edits or structured slice copies so
/// nested fixes inside moved ranges can be composed in one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeFix {
    Edits(Vec<Edit>),
    Pieces { start: u32, end: u32, pieces: Vec<FixPiece> },
}

impl NativeFix {
    /// Materialize this fix into plain [`Edit`]s against `source`.
    pub fn materialize(&self, source: &str) -> Vec<Edit> {
        match self {
            Self::Edits(edits) => edits.clone(),
            Self::Pieces { start, end, pieces } => {
                let mut text = String::with_capacity(end.saturating_sub(*start) as usize);

                for piece in pieces {
                    match piece {
                        FixPiece::Copy(from, to) => text.push_str(source.get(*from as usize..*to as usize).unwrap_or_default()),
                        FixPiece::Literal(lit) => text.push_str(lit),
                    }
                }

                vec![Edit::new(*start, *end, text)]
            }
        }
    }
}

/// One finding from a native rule, positioned by byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: &'static str,
    pub span: Span,
    pub message: String,
    /// Optional configured entry name, appended to the diagnostic rule code.
    pub name: Option<String>,
    /// A safe fix: edits against the source the rule saw. Must not overlap.
    pub fix: Option<Rc<NativeFix>>,
}

/// What a rule can see and report into.
pub struct Context<'s, 'a> {
    pub semantic: &'s Semantic<'a>,
    /// Repository-relative path, forward slashes.
    pub rel: &'s str,
    /// Whether the caller wants autofix edits computed.
    pub fix: bool,
    /// Whether the caller wants full diagnostic messages formatted.
    pub collect_diagnostics: bool,
    rule: &'static str,
    findings: &'s mut Vec<Finding>,
    /// Per-file state shared between rules; see [`Context::shared`].
    shared: FxHashMap<TypeId, Rc<dyn Any>>,
}

impl<'s, 'a> Context<'s, 'a> {
    pub fn new(semantic: &'s Semantic<'a>, rel: &'s str, findings: &'s mut Vec<Finding>) -> Self {
        Self::new_with(semantic, rel, findings, true, true)
    }

    pub fn new_with(semantic: &'s Semantic<'a>, rel: &'s str, findings: &'s mut Vec<Finding>, fix: bool, collect_diagnostics: bool) -> Self {
        Self { semantic, rel, fix, collect_diagnostics, rule: "", findings, shared: FxHashMap::default() }
    }

    /// Per-file state shared by every rule that asks for a `T`: built by `init`
    /// on first use, then reused for the rest of the file.
    pub fn shared<T: Any>(&mut self, init: impl FnOnce(&Semantic<'a>) -> T) -> Rc<T> {
        let semantic = self.semantic;
        let state = self.shared.entry(TypeId::of::<T>()).or_insert_with(|| Rc::new(init(semantic)));

        Rc::clone(state).downcast::<T>().unwrap_or_else(|_| unreachable!("shared state is keyed by its type"))
    }

    pub fn source(&self) -> &'a str {
        self.semantic.source_text()
    }

    /// Point the context at the rule about to run.
    pub fn enter(&mut self, rule: &'static str) {
        self.rule = rule;
    }

    pub fn report(&mut self, span: Span, message: impl Into<String>) {
        self.report_with_shared_fix(span, message, None);
    }

    pub fn report_named(&mut self, span: Span, name: &str, message: &str) {
        self.findings.push(Finding { rule: self.rule, span, message: message.to_owned(), name: Some(name.to_owned()), fix: None });
    }

    pub fn report_with_fix(&mut self, span: Span, message: impl Into<String>, fix: Vec<Edit>) {
        let fix = (!fix.is_empty()).then(|| Rc::new(NativeFix::Edits(fix)));

        self.report_with_shared_fix(span, message, fix);
    }

    pub fn report_with_shared_fix(&mut self, span: Span, message: impl Into<String>, fix: Option<Rc<NativeFix>>) {
        self.findings.push(Finding { rule: self.rule, span, message: message.into(), name: None, fix });
    }
}

pub trait Rule: Send + Sync {
    /// The full name, `plugin/rule`, as written in `[lint.rules]`.
    fn name(&self) -> &'static str;

    /// AST node types [`Rule::run`] inspects, or `None` to visit every node.
    /// Returning an empty slice skips the node walk for rules that only use
    /// [`Rule::run_once`].
    fn handles(&self) -> Option<&'static [AstType]> {
        None
    }

    /// Whether this rule can ever emit a safe autofix.
    fn is_fixable(&self) -> bool {
        false
    }

    /// Called for every node in source order.
    fn run<'a>(&self, node: &AstNode<'a>, ctx: &mut Context<'_, 'a>) {
        let _ = (node, ctx);
    }

    /// Called once per file, before the node walk.
    fn run_once(&self, ctx: &mut Context<'_, '_>) {
        let _ = ctx;
    }
}

/// Builds a rule from its options: the elements after the severity in
/// `[severity, options...]`, or an empty slice.
pub type Factory = fn(&[serde_json::Value]) -> Result<Box<dyn Rule>, String>;

/// A JavaScript string as UTF-8, with each lone surrogate replaced by
/// U+FFFD, as a JSON decoder reads one; borrowed unless it holds one.
pub fn lossy(value: oxc_str::JSStr<'_>) -> Cow<'_, str> {
    value.as_str().map_or_else(|| Cow::Owned(value.chars().map(|c| c.to_char().unwrap_or('\u{fffd}')).collect()), Cow::Borrowed)
}

/// A JavaScript string as an identity: distinct strings stay distinct. A
/// lone surrogate is written as U+FFFD followed by its code unit in four hex
/// digits, and U+FFFD itself as U+FFFD `fffd`, the encoding oxc used before
/// `JSStr`. Use [`lossy`] for text a user reads.
pub fn identity(value: oxc_str::JSStr<'_>) -> Cow<'_, str> {
    match value.as_str() {
        Some(text) if !text.contains('\u{fffd}') => Cow::Borrowed(text),
        _ => Cow::Owned(
            value
                .chars()
                .map(|c| match c.to_char() {
                    Some('\u{fffd}') => "\u{fffd}fffd".to_owned(),
                    Some(c) => c.to_string(),
                    None => format!("\u{fffd}{:04x}", c.to_u32()),
                })
                .collect(),
        ),
    }
}

/// Every native rule, by full name.
pub fn registry() -> impl Iterator<Item = (&'static str, Factory)> {
    anti_slop::RULES
        .iter()
        .chain(anti_slop_effect::RULES)
        .chain(anti_slop_martinfowler::RULES)
        .chain(boundaries::RULES)
        .chain(naming::RULES)
        .chain(nkzw::RULES)
        .chain(no_only_tests::RULES)
        .chain(observability::RULES)
        .chain(perf::RULES)
        .chain(perfectionist::RULES)
        .chain(quality::RULES)
        .chain(react_native::RULES)
        .copied()
}

/// Precomputed AST-type dispatch table for a configured set of native rules.
pub struct Dispatch {
    active: Vec<u16>,
    by_type: Box<[Vec<u16>; 256]>,
    has_node_rules: bool,
}

impl Default for Dispatch {
    fn default() -> Self {
        Self { active: Vec::new(), by_type: Box::new(std::array::from_fn(|_| Vec::new())), has_node_rules: false }
    }
}

impl Dispatch {
    pub fn build(rules: &[Box<dyn Rule>]) -> Self {
        Self::build_filtered(rules, |_| true)
    }

    pub fn build_fixable(rules: &[Box<dyn Rule>]) -> Self {
        Self::build_filtered(rules, |rule| rule.is_fixable())
    }

    fn build_filtered(rules: &[Box<dyn Rule>], include: impl Fn(&dyn Rule) -> bool) -> Self {
        let mut active = Vec::new();
        let mut by_type: Box<[Vec<u16>; 256]> = Box::new(std::array::from_fn(|_| Vec::new()));
        let mut has_node_rules = false;

        for (index, rule) in rules.iter().enumerate() {
            if !include(rule.as_ref()) {
                continue;
            }

            let Ok(idx) = u16::try_from(index) else {
                continue;
            };

            active.push(idx);

            match rule.handles() {
                Some(&[]) => {}
                Some(types) => {
                    has_node_rules = true;

                    for &ty in types {
                        let slot = &mut by_type[ty as usize];

                        if !slot.contains(&idx) {
                            slot.push(idx);
                        }
                    }
                }
                None => {
                    has_node_rules = true;

                    for slot in &mut by_type {
                        slot.push(idx);
                    }
                }
            }
        }

        Self { active, by_type, has_node_rules }
    }
}

/// Run `rules` over one file using a precomputed [`Dispatch`] table.
pub fn run_all_dispatched(
    rules: &[Box<dyn Rule>],
    dispatch: &Dispatch,
    semantic: &Semantic<'_>,
    rel: &str,
    fix: bool,
    collect_diagnostics: bool,
) -> Vec<Finding> {
    if dispatch.active.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();
    let mut ctx = Context::new_with(semantic, rel, &mut findings, fix, collect_diagnostics);

    for &idx in &dispatch.active {
        let rule = &rules[usize::from(idx)];

        ctx.enter(rule.name());
        rule.run_once(&mut ctx);
    }

    if dispatch.has_node_rules {
        for node in semantic.nodes().iter() {
            let interested = &dispatch.by_type[node.kind().ty() as usize];

            for &idx in interested {
                let rule = &rules[usize::from(idx)];

                ctx.enter(rule.name());
                rule.run(node, &mut ctx);
            }
        }
    }

    findings
}

/// Run `rules` over one file.
pub fn run_all(rules: &[Box<dyn Rule>], semantic: &Semantic<'_>, rel: &str) -> Vec<Finding> {
    let dispatch = Dispatch::build(rules);

    run_all_dispatched(rules, &dispatch, semantic, rel, true, true)
}
