//! What one module imports and exports, read from its syntax alone.

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, BindingPattern, Declaration, ExportDefaultDeclarationKind, Expression, ImportDeclaration, ImportDeclarationSpecifier, ModuleExportName,
    Statement, TSEnumDeclaration, TSEnumMemberName, TSImportTypeQualifier, TSModuleReference, TSTypeName,
};
use oxc_ast_visit::Visit;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};
use rustc_hash::{FxHashMap, FxHashSet};

/// How an import reaches its module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Static,
    ReExport,
    Dynamic,
    Require,
}

/// Which exports of the target an import uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Uses {
    Nothing,
    Names(Vec<String>),
    All,
}

#[derive(Debug, Clone)]
pub struct Import {
    pub specifier: String,
    /// The span of the specifier text.
    pub span: Span,
    pub uses: Uses,
    pub type_only: bool,
    pub kind: Kind,
}

#[derive(Debug, Clone)]
pub struct Export {
    pub name: String,
    pub span: Span,
    pub is_type: bool,
    /// The local binding a non-re-export exports.
    pub local: Option<String>,
    /// For a re-export: the import it comes through, and the name it takes
    /// from there (`None` for `export * as name`).
    pub from: Option<(usize, Option<String>)>,
}

#[derive(Debug, Default)]
pub struct Facts {
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    /// Imports re-exported with `export * from`.
    pub stars: Vec<usize>,
    /// Modules named by `declare module "name"`.
    pub ambient: Vec<String>,
    /// String literals, when asked for: tooling files name packages in them.
    pub strings: Vec<String>,
    /// Top-level enums: each name, with the name and span of every member.
    pub enums: Vec<(String, Vec<(String, Span)>)>,
    /// Per local binding, the members read from it: `E.M`, `E["M"]`, or `E.M`
    /// as a type.
    pub members: FxHashMap<String, FxHashSet<String>>,
    /// Local bindings read whole: not through a member, not as a type name,
    /// and not to export them.
    pub whole: FxHashSet<String>,
    /// Per imported local binding: the import it comes through and the name
    /// it takes from there.
    pub bindings: FxHashMap<String, (usize, String)>,
    /// Identifier references, by start offset, that do not read their binding
    /// whole.
    partial: FxHashSet<u32>,
    /// Identifier references per name, and how many of them are export
    /// specifiers (`export { name }`, `export default name`).
    references: FxHashMap<String, (u32, u32)>,
}

/// The facts of the module at `rel` with source `text`. MDX contributes its
/// `import` and `export` lines; anything that does not parse contributes what
/// the parser recovered.
pub fn read(rel: &str, text: &str, strings: bool) -> Facts {
    let mdx;
    let (text, source_type) = if rel.rsplit_once('.').is_some_and(|(_, extension)| extension == "mdx") {
        mdx = esm_lines(text);
        (mdx.as_str(), SourceType::tsx())
    } else {
        match SourceType::from_path(rel) {
            Ok(source_type) => (text, source_type),
            Err(_) => return Facts::default(),
        }
    };

    let allocator = Allocator::default();
    let parsed =
        Parser::new(&allocator, text, source_type).with_options(ParseOptions { allow_return_outside_function: true, ..ParseOptions::default() }).parse();
    let mut facts = Facts::default();
    let (types, values) = declared_names(&parsed.program.body);

    for statement in &parsed.program.body {
        facts.statement(statement, &types, &values);

        if let Some(declaration) = enum_of(statement) {
            facts.enums.push(enum_members(declaration));
        }
    }

    let mut expressions = Expressions { facts: &mut facts, strings };

    expressions.visit_program(&parsed.program);

    facts
}

/// MDX with every line that is not part of an `import` or `export` block
/// blanked, so offsets still point into the original text.
fn esm_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end();

        if trimmed.is_empty() {
            inside = false;
        } else if line.starts_with("import ") || line.starts_with("export ") {
            inside = true;
        }

        if inside {
            out.push_str(line);
        } else {
            out.extend(line.chars().map(|c| if c == '\n' { '\n' } else { ' ' }));
        }
    }

    out
}

/// Top-level names declared only as types, and names declared as values.
fn declared_names(body: &[Statement<'_>]) -> (FxHashSet<String>, FxHashSet<String>) {
    let mut types = FxHashSet::default();
    let mut values = FxHashSet::default();

    for statement in body {
        let declaration = match statement {
            Statement::ExportDeclaration(export) => &export.declaration,
            Statement::ImportDeclaration(import) => {
                for specifier in import.specifiers.iter().flatten() {
                    let (local, is_type) = match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => (&s.local, s.import_kind.is_type()),
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (&s.local, false),
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, false),
                    };
                    let set = if is_type || import.import_kind.is_type() { &mut types } else { &mut values };

                    set.insert(local.name.to_string());
                }
                continue;
            }
            other => match other.as_declaration() {
                Some(declaration) => declaration,
                None => continue,
            },
        };

        for (name, _, is_type) in declaration_names(declaration) {
            if is_type { &mut types } else { &mut values }.insert(name);
        }
    }

    types.retain(|name| !values.contains(name));

    (types, values)
}

/// The names a declaration binds, with their spans and whether each is a type.
fn declaration_names(declaration: &Declaration<'_>) -> Vec<(String, Span, bool)> {
    let one = |name: &str, span: Span, is_type: bool| vec![(name.to_owned(), span, is_type)];

    match declaration {
        Declaration::VariableDeclaration(variable) => variable.declarations.iter().flat_map(|declarator| pattern_names(&declarator.id)).collect(),
        Declaration::FunctionDeclaration(function) => function.id.as_ref().map_or_else(Vec::new, |id| one(&id.name, id.span, false)),
        Declaration::ClassDeclaration(class) => class.id.as_ref().map_or_else(Vec::new, |id| one(&id.name, id.span, false)),
        Declaration::TSTypeAliasDeclaration(alias) => one(&alias.id.name, alias.id.span, true),
        Declaration::TSInterfaceDeclaration(interface) => one(&interface.id.name, interface.id.span, true),
        Declaration::TSEnumDeclaration(enumeration) => one(&enumeration.id.name, enumeration.id.span, false),
        Declaration::TSNamespaceDeclaration(namespace) => one(&namespace.id.name, namespace.id.span, false),
        Declaration::TSImportEqualsDeclaration(import) => one(&import.id.name, import.id.span, import.import_kind.is_type()),
        Declaration::TSExternalModuleDeclaration(_) | Declaration::TSGlobalDeclaration(_) => Vec::new(),
    }
}

/// The enum a top-level statement declares, exported or not.
fn enum_of<'s, 'a>(statement: &'s Statement<'a>) -> Option<&'s TSEnumDeclaration<'a>> {
    let declaration = match statement {
        Statement::ExportDeclaration(export) => &export.declaration,
        other => other.as_declaration()?,
    };

    match declaration {
        Declaration::TSEnumDeclaration(declaration) => Some(declaration),
        _ => None,
    }
}

fn enum_members(declaration: &TSEnumDeclaration<'_>) -> (String, Vec<(String, Span)>) {
    let members = declaration
        .body
        .members
        .iter()
        .filter_map(|member| {
            let name = match &member.id {
                TSEnumMemberName::Identifier(id) => id.name.to_string(),
                TSEnumMemberName::String(literal) | TSEnumMemberName::ComputedString(literal) => crate::rules::lossy(literal.value).into_owned(),
                TSEnumMemberName::ComputedTemplateString(template) => crate::rules::lossy(template.single_quasi()?).into_owned(),
            };

            Some((name, member.id.span()))
        })
        .collect();

    (declaration.id.name.to_string(), members)
}

fn pattern_names(pattern: &BindingPattern<'_>) -> Vec<(String, Span, bool)> {
    pattern.get_binding_identifiers().into_iter().map(|id| (id.name.to_string(), id.span, false)).collect()
}

fn export_name(name: &ModuleExportName<'_>) -> String {
    name.name().to_string()
}

impl Facts {
    /// Whether the module refers to its binding `local` other than to export it.
    pub fn used_locally(&self, local: &str) -> bool {
        self.references.get(local).is_some_and(|(all, exported)| all > exported)
    }

    /// Record a read of `member` from the binding `object`, whose reference
    /// starts at `span`.
    fn member(&mut self, object: &str, span: Span, member: &str) {
        self.partial.insert(span.start);
        self.members.entry(object.to_owned()).or_default().insert(member.to_owned());
    }

    fn import(&mut self, specifier: &str, span: Span, uses: Uses, type_only: bool, kind: Kind) -> usize {
        self.imports.push(Import { specifier: specifier.to_owned(), span, uses, type_only, kind });
        self.imports.len() - 1
    }

    fn statement(&mut self, statement: &Statement<'_>, types: &FxHashSet<String>, values: &FxHashSet<String>) {
        match statement {
            Statement::ImportDeclaration(import) => {
                let (uses, type_only) = import_uses(import);
                let at = self.import(&crate::rules::lossy(import.source.value), import.source.span, uses, type_only, Kind::Static);

                for specifier in import.specifiers.iter().flatten() {
                    let (local, imported) = match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => (&s.local, export_name(&s.imported)),
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (&s.local, "default".to_owned()),
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => continue,
                    };

                    self.bindings.insert(local.name.to_string(), (at, imported));
                }
            }
            Statement::ExportDeclaration(export) => {
                if let Declaration::TSExternalModuleDeclaration(module) = &export.declaration {
                    self.ambient.push(crate::rules::lossy(module.id.value).into_owned());
                }

                for (name, span, is_type) in declaration_names(&export.declaration) {
                    self.exports.push(Export { local: Some(name.clone()), name, span, is_type, from: None });
                }
            }
            Statement::ExportNamedDeclaration(export) => {
                for specifier in &export.specifiers {
                    let local = export_name(&specifier.local);
                    let is_type = export.export_kind.is_type() || specifier.export_kind.is_type() || (types.contains(&local) && !values.contains(&local));

                    self.references.entry(local.clone()).or_default().1 += 1;
                    self.partial.insert(specifier.local.span().start);
                    self.exports.push(Export {
                        name: export_name(&specifier.exported),
                        span: specifier.exported.span(),
                        is_type,
                        local: Some(local),
                        from: None,
                    });
                }
            }
            Statement::ExportFromDeclaration(export) => {
                let type_only = export.export_kind.is_type() || (!export.specifiers.is_empty() && export.specifiers.iter().all(|s| s.export_kind.is_type()));
                let source = &export.source;
                let at = self.import(&crate::rules::lossy(source.value), source.span, Uses::Nothing, type_only, Kind::ReExport);

                for specifier in &export.specifiers {
                    self.exports.push(Export {
                        name: export_name(&specifier.exported),
                        span: specifier.exported.span(),
                        is_type: type_only || specifier.export_kind.is_type(),
                        local: None,
                        from: Some((at, Some(export_name(&specifier.local)))),
                    });
                }
            }
            Statement::ExportAllDeclaration(export) => {
                let source = &export.source;
                let type_only = export.export_kind.is_type();
                let at = self.import(&crate::rules::lossy(source.value), source.span, Uses::Nothing, type_only, Kind::ReExport);

                match &export.exported {
                    Some(name) => {
                        self.exports.push(Export { name: export_name(name), span: name.span(), is_type: type_only, local: None, from: Some((at, None)) });
                    }
                    None => self.stars.push(at),
                }
            }
            Statement::ExportDefaultDeclaration(export) => {
                let is_type = matches!(export.declaration, ExportDefaultDeclarationKind::TSInterfaceDeclaration(_));
                let local = match &export.declaration {
                    ExportDefaultDeclarationKind::Identifier(id) => {
                        self.references.entry(id.name.to_string()).or_default().1 += 1;
                        self.partial.insert(id.span.start);
                        None
                    }
                    ExportDefaultDeclarationKind::FunctionDeclaration(function) => function.id.as_ref().map(|id| id.name.to_string()),
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => class.id.as_ref().map(|id| id.name.to_string()),
                    _ => None,
                };

                self.exports.push(Export { name: "default".to_owned(), span: Span::new(export.span.start, export.span.start + 6), is_type, local, from: None });
            }
            Statement::TSExportAssignment(export) => {
                self.exports.push(Export { name: "default".to_owned(), span: export.span, is_type: false, local: None, from: None });
            }
            Statement::TSImportEqualsDeclaration(import) => {
                if let TSModuleReference::ExternalModuleReference(reference) = &import.module_reference {
                    let source = &reference.expression;

                    self.import(&crate::rules::lossy(source.value), source.span, Uses::All, import.import_kind.is_type(), Kind::Require);
                }
            }
            Statement::TSExternalModuleDeclaration(module) => self.ambient.push(crate::rules::lossy(module.id.value).into_owned()),
            _ => {}
        }
    }
}

/// What an `import` declaration uses, and whether it imports only types.
fn import_uses(import: &ImportDeclaration<'_>) -> (Uses, bool) {
    let declared_type = import.import_kind.is_type();
    let Some(specifiers) = import.specifiers.as_ref().filter(|specifiers| !specifiers.is_empty()) else {
        return (Uses::Nothing, declared_type);
    };
    let mut names = Vec::new();
    let mut all = false;
    let mut every_type = true;

    for specifier in specifiers {
        match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                every_type &= s.import_kind.is_type();
                names.push(export_name(&s.imported));
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                every_type = false;
                names.push("default".to_owned());
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                every_type = false;
                all = true;
            }
        }
    }

    (if all { Uses::All } else { Uses::Names(names) }, declared_type || every_type)
}

/// `import()`, `require()`, `require.resolve()` and `import("x").T` anywhere
/// in the module.
struct Expressions<'f> {
    facts: &'f mut Facts,
    strings: bool,
}

impl<'a> Visit<'a> for Expressions<'_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        match kind {
            AstKind::IdentifierReference(id) => {
                self.facts.references.entry(id.name.to_string()).or_default().0 += 1;

                if !self.facts.partial.contains(&id.span.start) {
                    self.facts.whole.insert(id.name.to_string());
                }
            }
            AstKind::StaticMemberExpression(member) => {
                if let Expression::Identifier(id) = &member.object {
                    self.facts.member(&id.name, id.span, &member.property.name);
                }
            }
            AstKind::ComputedMemberExpression(member) => {
                if let (Expression::Identifier(id), Expression::StringLiteral(property)) = (&member.object, &member.expression) {
                    self.facts.member(&id.name, id.span, &crate::rules::lossy(property.value));
                }
            }
            AstKind::TSQualifiedName(name) => {
                if let TSTypeName::IdentifierReference(id) = &name.left {
                    self.facts.member(&id.name, id.span, &name.right.name);
                }
            }
            AstKind::TSTypeReference(reference) => {
                if let TSTypeName::IdentifierReference(id) = &reference.type_name {
                    self.facts.partial.insert(id.span.start);
                }
            }
            AstKind::StringLiteral(literal) if self.strings => self.facts.strings.push(crate::rules::lossy(literal.value).into_owned()),
            AstKind::ImportExpression(import) => {
                if let Some((specifier, span)) = literal(&import.source) {
                    self.facts.import(&specifier, span, Uses::All, false, Kind::Dynamic);
                }
            }
            AstKind::CallExpression(call) => {
                let uses = match &call.callee {
                    Expression::Identifier(id) if id.name == "require" => Uses::All,
                    Expression::StaticMemberExpression(member)
                        if member.property.name == "resolve" && matches!(&member.object, Expression::Identifier(id) if id.name == "require") =>
                    {
                        Uses::Nothing
                    }
                    _ => return,
                };

                if let Some((specifier, span)) = call.arguments.first().and_then(Argument::as_expression).and_then(literal) {
                    self.facts.import(&specifier, span, uses, false, Kind::Require);
                }
            }
            AstKind::TSImportType(import) => {
                let uses = match &import.qualifier {
                    Some(qualifier) => Uses::Names(vec![first_qualifier(qualifier)]),
                    None => Uses::All,
                };

                self.facts.import(&crate::rules::lossy(import.source.value), import.source.span, uses, true, Kind::Static);
            }
            _ => {}
        }
    }
}

fn first_qualifier(qualifier: &TSImportTypeQualifier<'_>) -> String {
    match qualifier {
        TSImportTypeQualifier::Identifier(id) => id.name.to_string(),
        TSImportTypeQualifier::QualifiedName(name) => first_qualifier(&name.left),
    }
}

fn literal(expression: &Expression<'_>) -> Option<(String, Span)> {
    match expression {
        Expression::StringLiteral(literal) => Some((crate::rules::lossy(literal.value).into_owned(), literal.span)),
        Expression::TemplateLiteral(template) if template.expressions.is_empty() => {
            template.quasis.first().and_then(|quasi| quasi.value.cooked).map(|cooked| (crate::rules::lossy(cooked).into_owned(), template.span))
        }
        _ => None,
    }
}
