//! The routing table and the `FormatDispatcher` installed on every format
//! session, after oxfmt's `embed/dispatcher.rs` and `embed/services.rs`.

use std::sync::Arc;

use fmtkit_config::{TrailingComma, TsFormat};
use oxc_formatter::{CssInJsTemplate, HtmlInJsTemplate, JsFormatOptions};
use oxc_formatter_core::{
    CoreFormatOptions, DispatchRequest, DispatchResponse, EmbeddedIr, FormatDispatcher, FormatOptions, FormatSession, LineEnding, SessionServices,
};
use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
use oxc_formatter_graphql::GraphqlFormatOptions;
use oxc_formatter_json::{JsonFormatOptions, JsonVariant};
use oxc_formatter_yaml::YamlFormatOptions;

use super::text::{self, TextOptions};

/// A language with an oxc formatter that builds IR the JS document absorbs.
enum NativeLanguage {
    Graphql,
    /// The request's dialect; css-in-js overrides it with SCSS.
    Css(CssVariant),
    Yaml,
    Json(JsonVariant),
}

/// The languages oxfmt hands to Prettier. HTML and Markdown format to text
/// here instead; Angular has no formatter outside Prettier.
enum TextLanguage {
    Html,
    Angular,
    Markdown,
}

enum Route {
    Native(NativeLanguage),
    Text(TextLanguage),
    Unsupported,
}

/// oxfmt's `route`, including its aliases.
fn route(language: &str) -> Route {
    match language {
        "graphql" | "gql" => Route::Native(NativeLanguage::Graphql),
        "css" => Route::Native(NativeLanguage::Css(CssVariant::Css)),
        "scss" => Route::Native(NativeLanguage::Css(CssVariant::Scss)),
        "less" => Route::Native(NativeLanguage::Css(CssVariant::Less)),
        "yaml" | "yml" => Route::Native(NativeLanguage::Yaml),
        "json" => Route::Native(NativeLanguage::Json(JsonVariant::Json)),
        "jsonc" => Route::Native(NativeLanguage::Json(JsonVariant::Jsonc)),
        "json5" => Route::Native(NativeLanguage::Json(JsonVariant::Json5)),
        "html" => Route::Text(TextLanguage::Html),
        "angular" => Route::Text(TextLanguage::Angular),
        "markdown" | "md" => Route::Text(TextLanguage::Markdown),
        _ => Route::Unsupported,
    }
}

/// The session services for formatting with `options`: the dispatcher and
/// nothing else (no string embedder, see the module docs; no Tailwind sorter,
/// which oxfmt only has under Node).
pub(crate) fn services(options: &TsFormat, js: &JsFormatOptions) -> SessionServices {
    SessionServices { dispatcher: Some(dispatcher(Options::new(options, js))), ..SessionServices::default() }
}

/// Every sub-formatter's options for one `[ts.format]`, mapped the way oxfmt's
/// `to_oxc_formatter_{css,graphql,yaml,json}` map `.oxfmtrc.json`. Keys
/// `[ts.format]` lacks (bracket spacing, prose wrap, quote props, object wrap)
/// keep oxfmt's defaults.
struct Options {
    css: CssFormatOptions,
    graphql: GraphqlFormatOptions,
    yaml: YamlFormatOptions,
    json: JsonFormatOptions,
    text: TextOptions,
}

impl Options {
    fn new(options: &TsFormat, js: &JsFormatOptions) -> Self {
        let core = CoreFormatOptions { indent_style: js.indent_style, indent_width: js.indent_width, line_width: js.line_width, line_ending: LineEnding::Lf };
        let trailing = options.trailing_comma != TrailingComma::None;

        let mut css = CssFormatOptions::default();

        css.apply_core(core);
        css.single_quote = options.single_quote.into();
        css.trailing_commas = if trailing { oxc_formatter_css::TrailingCommas::Always } else { oxc_formatter_css::TrailingCommas::Never };

        let mut graphql = GraphqlFormatOptions::default();

        graphql.apply_core(core);

        let mut yaml = YamlFormatOptions::default();

        yaml.apply_core(core);
        yaml.single_quote = options.single_quote.into();
        yaml.trailing_commas = if trailing { oxc_formatter_yaml::TrailingCommas::Always } else { oxc_formatter_yaml::TrailingCommas::Never };

        let mut json = JsonFormatOptions::default();

        json.apply_core(core);
        json.single_quote = options.single_quote.into();
        json.trailing_commas = if trailing { oxc_formatter_json::TrailingCommas::Always } else { oxc_formatter_json::TrailingCommas::Never };

        Self { css, graphql, yaml, json, text: TextOptions::new(options, js, css) }
    }
}

/// oxfmt's `build_dispatcher` without the Node fallback: native languages
/// format to IR, HTML and Markdown through the text channel, the rest stays.
fn dispatcher(options: Options) -> FormatDispatcher {
    Arc::new(move |session: &FormatSession<'_>, request: DispatchRequest<'_>| {
        let code = request.text;

        Ok(match route(request.language) {
            Route::Native(NativeLanguage::Graphql) => native(oxc_formatter_graphql::format_to_ir(session, code, options.graphql)),
            Route::Native(NativeLanguage::Css(_)) if unclosed_comment(code) => DispatchResponse::PreserveOriginal,
            Route::Native(NativeLanguage::Css(variant)) => {
                // css-in-js parses as SCSS with oxc_formatter's `${}` placeholders.
                let in_js = request.parent_context_as::<CssInJsTemplate>().is_some();
                let (variant, embedded_in) = if in_js { (CssVariant::Scss, Some(CssEmbeddedIn::CssInJsTemplate)) } else { (variant, None) };

                match oxc_formatter_css::format_to_ir(session, code, CssFormatOptions { variant, ..options.css }, embedded_in) {
                    // Stray semicolons format to nothing, and oxc_formatter wraps
                    // the result in a `block_indent` that must not be empty (see
                    // `docs/known-issues.md`).
                    Ok(EmbeddedIr { ir }) if ir.is_empty() => DispatchResponse::PreserveOriginal,
                    result => native(result),
                }
            }
            Route::Native(NativeLanguage::Yaml) => native(oxc_formatter_yaml::format_to_ir(session, code, options.yaml)),
            Route::Native(NativeLanguage::Json(variant)) => {
                native(oxc_formatter_json::format_to_ir(session, code, JsonFormatOptions { variant, ..options.json }))
            }
            Route::Text(TextLanguage::Html) => match text::html(code, &options.text) {
                Some(formatted) => {
                    // The child indents its roots where the backticks hug them, as
                    // oxc's own HTML formatter does for html-in-js.
                    let hugged = request.parent_context_as::<HtmlInJsTemplate>().is_some_and(|template| template.indent_multiple_roots);
                    let ir = text::into_ir(session, &formatted, options.text.indent_width);

                    DispatchResponse::Formatted(EmbeddedIr { ir: if hugged && text::has_multiple_roots(code) { text::indented(session, ir) } else { ir } })
                }
                None => DispatchResponse::PreserveOriginal,
            },
            Route::Text(TextLanguage::Markdown) => match text::markdown(code, &options.text) {
                Some(formatted) => DispatchResponse::Formatted(EmbeddedIr { ir: text::into_ir(session, &formatted, options.text.indent_width) }),
                None => DispatchResponse::PreserveOriginal,
            },
            Route::Text(TextLanguage::Angular) | Route::Unsupported => DispatchResponse::PreserveOriginal,
        })
    })
}

/// Whether `css` ends inside a `/*` comment. oxc_formatter_css prints such a
/// comment through the end of the template, including the indentation
/// oxc_formatter put before the closing backtick, so every run adds a line
/// (see `docs/known-issues.md`). A `/*` inside a quoted string is not a comment.
fn unclosed_comment(css: &str) -> bool {
    let bytes = css.as_bytes();
    let mut i = 0;

    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\\' => i += 2,
            b'/' if bytes.get(i + 1) == Some(&b'*') => match css.get(i + 2..).and_then(|rest| rest.find("*/")) {
                Some(end) => i += end + 4,
                None => return true,
            },
            b'\'' | b'"' => {
                i += 1;

                while let Some(&next) = bytes.get(i) {
                    i += if next == b'\\' { 2 } else { 1 };

                    if next == byte {
                        break;
                    }
                }
            }
            _ => i += 1,
        }
    }

    false
}

/// A native branch's result: a parse failure keeps the template as written.
fn native<E>(result: Result<EmbeddedIr<'_>, E>) -> DispatchResponse<'_> {
    result.map_or(DispatchResponse::PreserveOriginal, DispatchResponse::Formatted)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fmtkit_config::TsFormat;
    use oxc_allocator::Allocator;
    use oxc_formatter_core::{CoreFormatOptions, DispatchRequest, FormatDispatcher, FormatOptions, FormatSession, InputKind, SessionServices};
    use oxc_formatter_css::{CssEmbeddedIn, CssFormatOptions, CssVariant};
    use oxc_span::SourceType;

    use super::{Options, native, services, unclosed_comment};
    use crate::format::js_options;

    /// `text` formatted as `language` and printed on its own; `None` when the
    /// dispatcher keeps it as written.
    fn dispatch(language: &str, text: &str) -> Option<String> {
        let options = TsFormat::default();
        let allocator = Allocator::default();
        let session = FormatSession::with_services(&allocator, InputKind::PhysicalFile, services(&options, &js_options(&options)));
        let request = DispatchRequest { language, text, input_kind: InputKind::Fragment, parent_context: None };

        session.dispatch_to_string(request, CoreFormatOptions::default().as_print_options()).expect("dispatches")
    }

    #[test]
    fn every_routed_language_formats() {
        for (language, text) in [
            ("graphql", "{ a }"),
            ("gql", "{ a }"),
            ("css", "a { color: red }"),
            ("scss", "a { color: red }"),
            ("less", "a { color: red }"),
            ("yaml", "a: 1"),
            ("yml", "a: 1"),
            ("json", "{ \"a\": 1 }"),
            ("jsonc", "{ \"a\": 1 }"),
            ("json5", "{ \"a\": 1 }"),
            ("html", "<div></div>"),
            ("markdown", "# a"),
            ("md", "# a"),
        ] {
            assert!(dispatch(language, text).is_some(), "{language} did not format");
        }
    }

    /// No JS template routes to YAML or JSON directly; they are reached from
    /// other embedded languages, so they are checked here. YAML cannot indent
    /// with tabs, so it nests by the configured width in spaces.
    #[test]
    fn yaml_and_json_format_to_a_fixed_point() {
        for (language, text, expected) in
            [("yaml", "a:   1\nb:\n  - x", "a: 1\nb:\n    - x"), ("json", "{\"a\":[1,2],\"b\":{}}", "{ \"a\": [1, 2], \"b\": {} }")]
        {
            let once = dispatch(language, text).expect("formats");

            assert_eq!(once.trim_end(), expected, "{language}");
            assert_eq!(dispatch(language, &once).as_deref(), Some(once.as_str()), "{language}");
        }
    }

    #[test]
    fn angular_unsupported_and_malformed_requests_stay_as_written() {
        for (language, text) in [
            ("angular", "<div></div>"),
            ("toml", "a = 1"),
            ("css", "a { color: red"),
            ("css", "a { color: red } /* x"),
            ("graphql", "query {"),
            ("yaml", "a: ["),
        ] {
            assert_eq!(dispatch(language, text), None, "{language} should be preserved");
        }
    }

    #[test]
    fn finds_a_comment_left_open_at_the_end() {
        for css in ["/*", "/**", "a {} /* x", "/* a */ b /*", "'\\'' /*"] {
            assert!(unclosed_comment(css), "{css:?}");
        }

        for css in ["", "/**/", "a { b: c } /* x */", "a { b: '/*' }", "a { b: \"/*\" }", "a { b: '\\'/*' }", "\\/*"] {
            assert!(!unclosed_comment(css), "{css:?}");
        }
    }

    /// oxc_formatter_css still formats stray semicolons to no IR at all, which
    /// oxc_formatter's `block_indent` around css-in-js refuses in debug builds.
    /// A failure here means oxc changed: check whether the empty-IR guard and
    /// its entry in `docs/known-issues.md` are still needed.
    #[test]
    fn stray_semicolons_still_format_to_no_ir_upstream() {
        let options = TsFormat::default();
        let css = CssFormatOptions { variant: CssVariant::Scss, ..Options::new(&options, &js_options(&options)).css };

        for text in [";", ";;", "\n  ;\n    "] {
            let allocator = Allocator::default();
            let session = FormatSession::with_services(&allocator, InputKind::PhysicalFile, SessionServices::default());
            let ir = oxc_formatter_css::format_to_ir(&session, text, css, Some(CssEmbeddedIn::CssInJsTemplate)).expect("parses");

            assert!(ir.ir.is_empty(), "{text:?}");
        }

        assert_eq!(dispatch("css", ";"), None);
    }

    /// oxc_formatter_css without the `unclosed_comment` guard. A failure here
    /// means oxc fixed the drift: drop the guard and its entry in
    /// `docs/known-issues.md`.
    #[test]
    fn an_unclosed_comment_in_css_in_js_still_drifts_upstream() {
        let options = TsFormat::default();
        let js = js_options(&options);
        let css = Options::new(&options, &js).css;
        let unguarded: FormatDispatcher = Arc::new(move |session: &FormatSession<'_>, request: DispatchRequest<'_>| {
            let css = CssFormatOptions { variant: CssVariant::Scss, ..css };

            Ok(native(oxc_formatter_css::format_to_ir(session, request.text, css, Some(CssEmbeddedIn::CssInJsTemplate))))
        });
        let services = SessionServices { dispatcher: Some(unguarded), ..SessionServices::default() };
        let run = |text: &str| crate::format::format(&Allocator::default(), text, SourceType::ts(), js_options(&options), &services).expect("formats");

        let once = run("({ s: css`/*` });\n");
        let twice = run(&once);

        assert_eq!(once, "({\n\ts: css`\n\t\t/*\n\t`,\n});\n");
        assert_eq!(twice, "({\n\ts: css`\n\t\t/*\n\t\n\t`,\n});\n");
    }
}
