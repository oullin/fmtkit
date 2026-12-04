//! `computeDependenciesBySortingNode`: which sorting nodes each sorting node
//! references, through the scope analysis.

use oxc_ast::AstKind;
use oxc_semantic::{NodeId, Semantic};
use oxc_span::Span;

use super::sort::Item;

/// One resolved reference inside a sorting node.
pub struct Reference<'a> {
    /// The identifier's node.
    pub node: NodeId,
    pub name: &'a str,
    /// The sorting node holding the identifier.
    pub referencing: usize,
}

fn containing(spans: &[Span], span: Span) -> Option<usize> {
    let idx = spans.partition_point(|outer| outer.start <= span.start);

    idx.checked_sub(1).filter(|&i| spans[i].end >= span.end)
}

/// The sorting nodes each sorting node depends on, from the identifiers in the
/// AST subtree rooted at `root`: the node declaring each resolved identifier
/// unless `ignore` skips it, plus whatever `additional` returns.
pub fn referenced_in_subtree<'a>(
    semantic: &Semantic<'a>,
    root: NodeId,
    spans: &[Span],
    ignore: impl Fn(&Reference<'a>) -> bool,
    additional: impl Fn(&Reference<'a>) -> Vec<usize>,
) -> Vec<Vec<usize>> {
    let mut found = vec![Vec::new(); spans.len()];

    if spans.len() < 2 {
        return found;
    }

    let nodes = semantic.nodes();
    let scoping = semantic.scoping();
    let min_start = spans[0].start;
    let max_end = spans[spans.len() - 1].end;
    let mut stack = Vec::with_capacity(32);

    stack.push(root);

    for index in root.index() + 1..nodes.len() {
        let id = NodeId::new(index);
        let parent = nodes.parent_id(id);

        while stack.last() != Some(&parent) {
            stack.pop();

            if stack.is_empty() {
                return found;
            }
        }

        stack.push(id);

        let AstKind::IdentifierReference(identifier) = nodes.kind(id) else { continue };
        let Some(symbol) = identifier.reference_id.get().and_then(|ref_id| scoping.get_reference(ref_id).symbol_id()) else { continue };
        let symbol_span = scoping.symbol_span(symbol);
        let in_range = symbol_span.start >= min_start && symbol_span.end <= max_end;
        let Some(referencing) = containing(spans, identifier.span) else { continue };
        let reference = Reference { node: id, name: identifier.name.as_str(), referencing };

        if in_range
            && !ignore(&reference)
            && let Some(declared) = containing(spans, symbol_span)
            && declared != referencing
        {
            found[referencing].push(declared);
        }

        let extra = additional(&reference);

        if !extra.is_empty() {
            found[referencing].extend(extra);
        }
    }

    found
}

/// `populateSortingNodeGroupsWithDependencies`.
pub fn apply(items: &mut [Item], referenced: &[Vec<usize>]) {
    let dependencies: Vec<Vec<String>> = referenced.iter().map(|nodes| nodes.iter().flat_map(|&node| items[node].dependency_names.clone()).collect()).collect();

    for (item, dependencies) in items.iter_mut().zip(dependencies) {
        item.dependencies = dependencies;
    }
}
