//! The `react-native/*` rules: what each reports, where, and what it leaves alone.

mod support;

use serde_json::{Value, json};
use support::{lint, only};

const COLOURS: &str = "react-native/no-color-literals";

/// `(line, column, message)` for every finding of `rule` in `code`, linted as `file`.
fn findings(options: &[Value], file: &str, code: &str) -> Vec<(u32, u32, String)> {
    let result = lint(&only(COLOURS, options), file, code, false);

    assert!(result.diagnostics.iter().all(|d| d.rule == COLOURS), "{:?}", result.diagnostics);

    result.diagnostics.into_iter().map(|d| (d.line, d.column, d.message)).collect()
}

fn sites(options: &[Value], file: &str, code: &str) -> Vec<(u32, u32)> {
    findings(options, file, code).into_iter().map(|(line, column, _)| (line, column)).collect()
}

const FIXTURE: &str = include_str!("fixtures/react-native/styles.tsx.txt");

#[test]
fn reports_colour_literals_in_style_sheets_style_props_and_typed_styles() {
    assert_eq!(
        sites(&[], "src/Card.tsx", FIXTURE),
        [(6, 27), (7, 18), (8, 25), (9, 28), (12, 46), (13, 24), (18, 54), (18, 104), (19, 61), (19, 114)],
        "a plain object, a theme reference, a non-colour key and a non-style attribute are left alone"
    );
    assert_eq!(findings(&[], "a.tsx", "const s = StyleSheet.create({ a: { color: ' #FFF ' } });")[0].2, "colour literal \"#FFF\" in color; use a theme colour");
}

#[test]
fn allow_and_exempt_keep_chosen_values_and_files() {
    let options = [json!({ "allow": ["Transparent", "#ffffff", "RGBA(0,0,0,0.2)"], "exempt": ["src/theme/**", "!src/theme/Card.tsx"] })];

    assert_eq!(sites(&options, "src/Card.tsx", FIXTURE), [(7, 18), (12, 46), (13, 24), (18, 54), (18, 104), (19, 61), (19, 114)]);
    assert_eq!(sites(&options, "src/theme/palette.tsx", FIXTURE), []);
    assert_eq!(sites(&options, "src/theme/Card.tsx", FIXTURE).len(), 7, "a later ! pattern re-includes a file");
}

#[test]
fn follows_style_sheet_aliases_and_style_composition() {
    let code = "\
const a = Sheet.create({ box: { color: 'red' } });
const b = StyleSheet.create({ box: { color: 'red' } });
const c: RN.StyleProp<RN.ViewStyle> = cond ? { color: 'red' } : [{ backgroundColor: x ?? 'blue' }];
const d = { color: 'red' } as TextStyle;
const e = StyleSheet.compose({ color: 'red' }, { color: 'red' });
";

    assert_eq!(sites(&[json!({ "styleSheetObjectNames": ["Sheet"] })], "a.ts", code), [(1, 40), (3, 55), (3, 90), (4, 20)]);
    assert_eq!(sites(&[], "a.ts", code), [(2, 45), (3, 55), (3, 90), (4, 20)]);
}

#[test]
fn leaves_non_colours_dynamic_values_and_declaration_files_alone() {
    let code = "\
const s = StyleSheet.create({
\ta: { color: theme.text, backgroundColor: `rgb(${r}, 0, 0)`, borderColor: 'inherit' },
\tb: { ['color']: 'red', ...base, colorScheme: 'dark' },
\tc: { nested: { color: 'red' } },
});
";

    assert_eq!(sites(&[], "a.ts", code), []);
    assert_eq!(sites(&[], "types.d.ts", "declare function f(s: ViewStyle): void;\nexport declare const s: { color: 'red' };"), []);
    assert_eq!(sites(&[], "a.js", "const s = StyleSheet.create({ a: { 'tintColor': 'red' } });"), [(1, 49)], "a quoted key counts");
}

#[test]
fn rejects_bad_options() {
    let error = |options: Value| {
        let config = fmtkit_config::Lint { bundled: false, rules: [(COLOURS.to_owned(), json!(["error", options]))].into(), ..Default::default() };

        fmtkit_lint::Linter::new(&config).err().map(|error| error.to_string()).unwrap_or_default()
    };

    assert!(error(json!({ "allow": [" "] })).contains("non-blank"));
    assert!(error(json!({ "colours": [] })).contains("unknown option"));
    assert!(error(json!({ "exempt": ["src/["] })).contains("exempt"));
    assert!(error(json!({ "allow": "red" })).contains("array of strings"));
}
