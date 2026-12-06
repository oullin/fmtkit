//! `react-native/no-color-literals`: a colour written as a literal in a style,
//! where a theme colour belongs.
//!
//! The baseline is `eslint-plugin-react-native`'s rule of the same name. It
//! reads the same places: each style of a `StyleSheet.create({...})` call, and
//! the value of every JSX attribute whose name contains `style` (`style`,
//! `contentContainerStyle`), through arrays, `?:` and `&&`/`||`/`??`. It also
//! reads object literals typed as a React Native style: a variable annotated
//! `ViewStyle`, `TextStyle`, `ImageStyle` or `StyleProp<...>`, or an object
//! written `as` or `satisfies` one of them.
//!
//! In each style object, a property whose name contains `color` in any case
//! (`color`, `backgroundColor`, `tintColor`) is reported when its value, or
//! either branch of a `?:` or logical expression, is a string that spells a
//! colour: a hex colour, `rgb()`, `rgba()`, `hsl()`, `hsla()`, or a CSS named
//! colour (`transparent` included). Each literal is reported once, where it
//! is written.
//!
//! Options: `{ allow?: [string], exempt?: [glob], styleSheetObjectNames?:
//! [string] = ["StyleSheet"] }`. `allow` lists colour values kept on purpose,
//! compared without case or whitespace; `exempt` lists files the rule skips.

use oxc_ast::AstKind;
use oxc_ast::ast::{Argument, Expression, JSXAttributeName, JSXAttributeValue, ObjectExpression, ObjectPropertyKind, TSType, TSTypeName};
use oxc_span::{GetSpan, Span};
use rustc_hash::FxHashSet;
use serde_json::Value;

use super::super::anti_slop_martinfowler::shared::Options;
use super::super::boundaries::Paths;
use super::super::{Context, Rule};

pub const NAME: &str = "react-native/no-color-literals";

/// The script extensions the rule reads.
const SCRIPTS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

/// The React Native style types an object literal can be written as.
const STYLE_TYPES: [&str; 4] = ["ViewStyle", "TextStyle", "ImageStyle", "StyleProp"];

pub fn build(options: &[Value]) -> Result<Box<dyn Rule>, String> {
    let parsed = Options::parse(options, &["allow", "exempt", "styleSheetObjectNames"])?;
    let allow = parsed.strings("allow", &[])?;
    let exempt = parsed.strings("exempt", &[])?;
    let objects = parsed.strings("styleSheetObjectNames", &["StyleSheet"])?;

    if allow.iter().chain(&exempt).chain(&objects).any(|item| item.trim().is_empty()) {
        return Err("allow, exempt and styleSheetObjectNames must be arrays of non-blank strings".into());
    }

    Ok(Box::new(NoColorLiterals { allow: allow.iter().map(|value| normalise(value)).collect(), exempt: Paths::parse("exempt", &exempt)?, objects }))
}

struct NoColorLiterals {
    /// Normalised colour values kept on purpose.
    allow: FxHashSet<String>,
    exempt: Paths,
    /// The names `StyleSheet.create` is called through.
    objects: Vec<String>,
}

impl Rule for NoColorLiterals {
    fn name(&self) -> &'static str {
        NAME
    }

    fn handles(&self) -> Option<&'static [oxc_ast::AstType]> {
        Some(&[])
    }

    fn run_once(&self, ctx: &mut Context<'_, '_>) {
        let rel = ctx.rel;
        let script = rel.rsplit_once('.').is_some_and(|(_, extension)| SCRIPTS.contains(&extension));

        let declaration = [".d.ts", ".d.mts", ".d.cts"].iter().any(|suffix| rel.ends_with(suffix));

        if !script || declaration || self.exempt.matches(rel) {
            return;
        }

        let mut found = Found { allow: &self.allow, seen: FxHashSet::default(), literals: Vec::new() };

        for node in ctx.semantic.nodes().iter() {
            match node.kind() {
                AstKind::CallExpression(call) if self.is_style_sheet(&call.callee) => {
                    if let Some(Expression::ObjectExpression(styles)) =
                        call.arguments.first().and_then(Argument::as_expression).map(Expression::get_inner_expression)
                    {
                        for property in &styles.properties {
                            if let ObjectPropertyKind::ObjectProperty(property) = property {
                                found.style(&property.value);
                            }
                        }
                    }
                }
                AstKind::JSXAttribute(attribute) => {
                    let named = match &attribute.name {
                        JSXAttributeName::Identifier(name) => name.name.to_ascii_lowercase().contains("style"),
                        JSXAttributeName::NamespacedName(_) => false,
                    };

                    if named
                        && let Some(JSXAttributeValue::ExpressionContainer(container)) = &attribute.value
                        && let Some(expression) = container.expression.as_expression()
                    {
                        found.style(expression);
                    }
                }
                AstKind::VariableDeclarator(declarator) => {
                    if let (Some(annotation), Some(init)) = (&declarator.type_annotation, &declarator.init)
                        && is_style_type(&annotation.type_annotation)
                    {
                        found.style(init);
                    }
                }
                AstKind::TSAsExpression(expression) if is_style_type(&expression.type_annotation) => found.style(&expression.expression),
                AstKind::TSSatisfiesExpression(expression) if is_style_type(&expression.type_annotation) => found.style(&expression.expression),
                _ => {}
            }
        }

        found.literals.sort_unstable_by_key(|(span, _)| span.start);

        for (span, message) in found.literals {
            ctx.report(span, message);
        }
    }
}

impl NoColorLiterals {
    /// Whether `callee` is `<StyleSheet>.create` for a configured object name.
    fn is_style_sheet(&self, callee: &Expression<'_>) -> bool {
        matches!(callee.get_inner_expression(), Expression::StaticMemberExpression(member)
            if member.property.name == "create"
                && matches!(&member.object, Expression::Identifier(object) if self.objects.iter().any(|name| *name == object.name.as_str())))
    }
}

/// Whether `annotation` names a React Native style type, bare or qualified
/// (`RN.ViewStyle`).
fn is_style_type(annotation: &TSType<'_>) -> bool {
    let TSType::TSTypeReference(reference) = annotation else {
        return false;
    };
    let name = match &reference.type_name {
        TSTypeName::IdentifierReference(id) => id.name.as_str(),
        TSTypeName::QualifiedName(name) => name.right.name.as_str(),
        TSTypeName::ThisExpression(_) => return false,
    };

    STYLE_TYPES.contains(&name)
}

/// The colour literals found so far, each once.
struct Found<'o> {
    allow: &'o FxHashSet<String>,
    seen: FxHashSet<u32>,
    literals: Vec<(Span, String)>,
}

impl Found<'_> {
    /// Read a style value: an object, or an array, `?:` or logical expression
    /// that leads to objects.
    fn style(&mut self, expression: &Expression<'_>) {
        match expression.get_inner_expression() {
            Expression::ObjectExpression(object) => self.object(object),
            Expression::ArrayExpression(array) => {
                for element in &array.elements {
                    if let Some(expression) = element.as_expression() {
                        self.style(expression);
                    }
                }
            }
            Expression::ConditionalExpression(conditional) => {
                self.style(&conditional.consequent);
                self.style(&conditional.alternate);
            }
            Expression::LogicalExpression(logical) => {
                self.style(&logical.left);
                self.style(&logical.right);
            }
            _ => {}
        }
    }

    fn object(&mut self, object: &ObjectExpression<'_>) {
        for property in &object.properties {
            let ObjectPropertyKind::ObjectProperty(property) = property else { continue };
            let Some(key) = property.key.static_name().filter(|_| !property.computed) else { continue };
            let key = super::super::lossy(key.as_js_str());

            if key.to_ascii_lowercase().contains("color") {
                self.value(&key, &property.value);
            }
        }
    }

    /// Read the value of the colour property `key`.
    fn value(&mut self, key: &str, expression: &Expression<'_>) {
        let text = match expression.get_inner_expression() {
            Expression::StringLiteral(literal) => super::super::lossy(literal.value),
            Expression::TemplateLiteral(template) => match template.single_quasi() {
                Some(quasi) => super::super::lossy(quasi),
                None => return,
            },
            Expression::ConditionalExpression(conditional) => {
                self.value(key, &conditional.consequent);
                self.value(key, &conditional.alternate);
                return;
            }
            Expression::LogicalExpression(logical) => {
                self.value(key, &logical.left);
                self.value(key, &logical.right);
                return;
            }
            _ => return,
        };
        let span = expression.get_inner_expression().span();

        if is_colour(&text) && !self.allow.contains(&normalise(&text)) && self.seen.insert(span.start) {
            self.literals.push((span, format!("colour literal {:?} in {key}; use a theme colour", text.trim())));
        }
    }
}

/// A colour value as `allow` compares it: lowercase, without whitespace.
fn normalise(value: &str) -> String {
    value.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect()
}

/// Whether `text` spells a colour: a hex colour of 3, 4, 6 or 8 digits,
/// `rgb()`, `rgba()`, `hsl()`, `hsla()`, or a CSS named colour.
pub fn is_colour(text: &str) -> bool {
    let value = normalise(text);

    if let Some(digits) = value.strip_prefix('#') {
        return matches!(digits.len(), 3 | 4 | 6 | 8) && digits.chars().all(|c| c.is_ascii_hexdigit());
    }

    if let Some(open) = value.find('(') {
        return matches!(&value[..open], "rgb" | "rgba" | "hsl" | "hsla") && value.ends_with(')');
    }

    NAMED.binary_search(&value.as_str()).is_ok()
}

/// The CSS named colours and `transparent`, sorted.
const NAMED: &[&str] = &[
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "transparent",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_colours_are_sorted_for_binary_search() {
        assert!(NAMED.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(NAMED.len(), 149, "148 CSS named colours and transparent");
    }

    #[test]
    fn recognises_colour_spellings() {
        for colour in [
            "#fff",
            "#FFFA",
            "#a0b1c2",
            "#a0b1c2ff",
            "rgb(0, 0, 0)",
            "RGBA(0,0,0,0.5)",
            "hsl(120 50% 50%)",
            "hsla(0, 0%, 0%, .2)",
            " Red ",
            "transparent",
            "RebeccaPurple",
        ] {
            assert!(is_colour(colour), "{colour}");
        }

        for other in ["#ff", "#fffff", "#ggg", "rgb(0,0,0", "calc(1px)", "url(x)", "bold", "", "inherit", "1px solid"] {
            assert!(!is_colour(other), "{other}");
        }
    }

    #[test]
    fn allow_values_compare_without_case_or_whitespace() {
        assert_eq!(normalise(" RGBA(0, 0, 0, 0.5) "), "rgba(0,0,0,0.5)");
    }
}
