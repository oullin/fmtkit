//! Native Rust port of `go/helper/format/imports.go`'s `importsAlreadyClean`
//! and `importsNeedGofmtSort`.

use super::ast::{Arena, DeclKind, File, GenDecl, GenKind, ImportSpec, Spec};

/// Reports whether `x/tools/imports` with `FormatOnly: true` and empty
/// `LocalPrefix` would leave the import declarations untouched.
pub(crate) fn imports_already_clean(src: &str, arena: &Arena, file: &File) -> bool {
    let mut non_c_imports = 0usize;
    let mut seen_non_import = false;

    for decl in &arena.decls[file.decls.as_range()] {
        let DeclKind::Gen(gd) = decl.kind else {
            seen_non_import = true;

            continue;
        };

        if gd.kind != GenKind::Import {
            seen_non_import = true;

            continue;
        }

        let specs = arena.spec_list(gd.specs);

        if seen_non_import || specs.is_empty() {
            return false;
        }

        if !decl_has_c_import(src, specs) {
            non_c_imports += 1;

            if non_c_imports > 1 {
                return false;
            }
        }

        if gd.lparen.is_some() && !import_block_clean(src, arena, &gd) {
            return false;
        }
    }

    true
}

/// Reports whether `ast.SortImports` (run by `gofmt`) could modify `file`.
pub(crate) fn imports_need_gofmt_sort(src: &str, arena: &Arena, file: &File) -> bool {
    for decl in &arena.decls[file.decls.as_range()] {
        let DeclKind::Gen(gd) = decl.kind else {
            return false;
        };

        if gd.kind != GenKind::Import {
            return false;
        }

        let specs = arena.spec_list(gd.specs);

        if gd.lparen.is_some() && specs.len() > 1 && decl_needs_gofmt_sort(src, arena, specs) {
            return true;
        }
    }

    false
}

fn decl_needs_gofmt_sort(src: &str, arena: &Arena, specs: &[Spec]) -> bool {
    for j in 1..specs.len() {
        let (Spec::Import(prev), Spec::Import(cur)) = (specs[j - 1], specs[j]) else {
            return true;
        };

        if arena.lines.line(cur.span.start) > 1 + arena.lines.line(prev.span.end) {
            continue;
        }

        let prev_raw = &src[prev.path.start as usize..prev.path.end as usize];
        let cur_raw = &src[cur.path.start as usize..cur.path.end as usize];

        if import_pair_out_of_order(src, &prev, &cur, prev_raw, cur_raw) {
            return true;
        }
    }

    false
}

fn import_block_clean(src: &str, arena: &Arena, gd: &GenDecl) -> bool {
    let specs = arena.spec_list(gd.specs);
    let Some(Spec::Import(last_spec)) = specs.last() else {
        return false;
    };
    let last_line = arena.lines.line(last_spec.span.start);

    if let Some(rparen) = gd.rparen
        && arena.lines.line(rparen) > last_line + 1
    {
        return false;
    }

    let mut prev: Option<ImportSpec> = None;
    let mut prev_group = -1i32;
    let mut prev_path: &str = "";

    for (i, spec) in specs.iter().enumerate() {
        let Spec::Import(cur) = *spec else {
            return false;
        };
        let raw = &src[cur.path.start as usize..cur.path.end as usize];
        let Some(cur_path) = unquote_import_path(raw) else {
            return false;
        };

        let cur_group = import_group_of(cur_path);
        let separated = i > 0 && prev.is_some_and(|p| arena.lines.line(cur.span.start) > 1 + arena.lines.line(p.span.end));

        if !separated
            && let Some(p) = prev
            && (cur_group != prev_group || import_pair_out_of_order(src, &p, &cur, prev_path, cur_path))
        {
            return false;
        }

        prev = Some(cur);
        prev_group = cur_group;
        prev_path = cur_path;
    }

    true
}

fn import_pair_out_of_order(src: &str, prev: &ImportSpec, cur: &ImportSpec, prev_path: &str, cur_path: &str) -> bool {
    if cur_path != prev_path {
        return cur_path < prev_path;
    }

    let prev_name = prev.name.map_or("", |id| id.text(src));
    let cur_name = cur.name.map_or("", |id| id.text(src));

    if cur_name != prev_name {
        return cur_name < prev_name;
    }

    let Some(prev_c) = prev.comment else {
        return true;
    };

    let prev_text = comment_text(&src[prev_c.start as usize..prev_c.end as usize]);
    let cur_text = cur.comment.map_or("", |c| comment_text(&src[c.start as usize..c.end as usize]));

    cur_text < prev_text
}

/// Approximate `(*ast.CommentGroup).Text()` for a single line/block comment.
fn comment_text(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("//") { rest.strip_prefix(' ').unwrap_or(rest) } else { raw }
}

fn decl_has_c_import(src: &str, specs: &[Spec]) -> bool {
    specs.iter().any(|s| matches!(s, Spec::Import(imp) if &src[imp.path.start as usize..imp.path.end as usize] == "\"C\""))
}

fn import_group_of(path: &str) -> i32 {
    if path.starts_with("appengine") {
        return 2;
    }

    let first = path.split('/').next().unwrap_or(path);

    i32::from(first.contains('.'))
}

fn unquote_import_path(raw: &str) -> Option<&str> {
    if raw.len() < 2 {
        return None;
    }

    let bytes = raw.as_bytes();

    if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' && !raw.contains('\\')) || (bytes[0] == b'`' && bytes[bytes.len() - 1] == b'`') {
        Some(&raw[1..raw.len() - 1])
    } else {
        None
    }
}
