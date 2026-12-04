//! Routing of embedded code by its language tag: a `<script lang>`, a
//! markup_fmt extension hint, or a Markdown fence info string.

use fmtkit_core::Lang;
use oxc_formatter_css::CssVariant;

/// What an embedded block holds and which formatter takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Embedded {
    Script(Lang),
    Style(CssVariant),
}

impl Embedded {
    /// Classify a language tag case-insensitively. Anything else is left as written.
    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        let embedded = match tag.len() {
            2 if tag.eq_ignore_ascii_case("ts") => Self::Script(Lang::Ts),
            2 if tag.eq_ignore_ascii_case("js") => Self::Script(Lang::Js),
            3 if tag.eq_ignore_ascii_case("tsx") => Self::Script(Lang::Tsx),
            3 if tag.eq_ignore_ascii_case("mts") => Self::Script(Lang::Mts),
            3 if tag.eq_ignore_ascii_case("cts") => Self::Script(Lang::Cts),
            3 if tag.eq_ignore_ascii_case("jsx") => Self::Script(Lang::Jsx),
            3 if tag.eq_ignore_ascii_case("mjs") => Self::Script(Lang::Mjs),
            3 if tag.eq_ignore_ascii_case("cjs") => Self::Script(Lang::Cjs),
            3 if tag.eq_ignore_ascii_case("css") => Self::Style(CssVariant::Css),
            4 if tag.eq_ignore_ascii_case("scss") => Self::Style(CssVariant::Scss),
            4 if tag.eq_ignore_ascii_case("less") => Self::Style(CssVariant::Less),
            7 if tag.eq_ignore_ascii_case("postcss") => Self::Style(CssVariant::Css),
            10 if tag.eq_ignore_ascii_case("typescript") => Self::Script(Lang::Ts),
            10 if tag.eq_ignore_ascii_case("javascript") => Self::Script(Lang::Js),
            _ => return None,
        };

        Some(embedded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_tags_follow_v1_and_keep_the_dialect() {
        for tag in ["ts", "TS", "tsx", "js", "JSX", "typescript", "javascript", "mjs", "cjs", "mts", "cts"] {
            assert!(matches!(Embedded::from_tag(tag), Some(Embedded::Script(_))), "{tag}");
        }

        assert_eq!(Embedded::from_tag("tsx"), Some(Embedded::Script(Lang::Tsx)));
        assert_eq!(Embedded::from_tag("JSX"), Some(Embedded::Script(Lang::Jsx)));
        assert_eq!(Embedded::from_tag("typescript"), Some(Embedded::Script(Lang::Ts)));
        assert_eq!(Embedded::from_tag("javascript"), Some(Embedded::Script(Lang::Js)));
    }

    #[test]
    fn style_tags_cover_what_oxc_supports() {
        assert_eq!(Embedded::from_tag("css"), Some(Embedded::Style(CssVariant::Css)));
        assert_eq!(Embedded::from_tag("SCSS"), Some(Embedded::Style(CssVariant::Scss)));
        assert_eq!(Embedded::from_tag("less"), Some(Embedded::Style(CssVariant::Less)));
        assert_eq!(Embedded::from_tag("postcss"), Some(Embedded::Style(CssVariant::Css)));
    }

    #[test]
    fn other_tags_are_left_alone() {
        for tag in ["json", "bash", "sh", "yaml", "html", "sass", "stylus", "coffee", ""] {
            assert_eq!(Embedded::from_tag(tag), None, "{tag}");
        }
    }
}
