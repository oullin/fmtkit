mod support;

use std::path::Path;

use fmtkit_config::{Config, Lint};
use fmtkit_core::Severity;
use fmtkit_lint::Linter;
use serde_json::{Value, json};
use support::{lint, messages, only};

const RULE: &str = "boundaries/restricted-calls";
const SCREEN: &str = "src/features/living/screens/Living.tsx";
const COMPONENT: &str = "src/features/living/components/Card.tsx";
const UI: &str = "src/shared/ui-v2/Card.tsx";
const HERMES: &str = "Hermes has no Array.prototype.toSorted, and Vitest on Node cannot catch it; use [...items].sort().";

fn options() -> Value {
    json!({"rules": [
        {
            "name": "hooks",
            "files": ["src/features/*/components/**/*.tsx", "src/features/*/screens/**/*.tsx", "!**/*.test.tsx", "!**/*.stories.tsx"],
            "calls": ["useState", "useQuery", "use*Store"],
            "message": "Move state into a feature composable."
        },
        {"name": "hermes", "files": ["**"], "members": ["toSorted"], "message": HERMES},
    ]})
}

fn findings(linter: &Linter, file: &str, source: &str) -> Vec<(u32, String)> {
    lint(linter, file, source, false).diagnostics.into_iter().map(|diagnostic| (diagnostic.line, diagnostic.rule)).collect()
}

#[test]
fn checks_bare_member_and_aliased_hook_calls_by_binding() {
    let linter = only(RULE, &[options()]);
    let source = "\
import { useState as useS } from 'react';
import { useQuery as getData } from '@tanstack/react-query';
import { useLivingStore as store } from '@/stores/living';
useState(0);
React.useState(0);
useS(0);
getData();
store();
zustand.useSessionStore();
function Local(useS: () => void) { useS(); }
const ref = React.useState;
object[dynamic]();
useFeature();
useStorage();
(React?.useState)();
React['useState']();
";
    let expected: Vec<_> = [4, 5, 6, 7, 8, 9, 15, 16].into_iter().map(|line| (line, format!("{RULE}/hooks"))).collect();

    assert_eq!(findings(&linter, SCREEN, source), expected);
    assert_eq!(findings(&linter, COMPONENT, source), expected);
    for file in ["src/features/living/screens/Living.test.tsx", "src/features/living/components/Card.stories.tsx", "src/features/living/screens/living.ts", UI]
    {
        assert_eq!(findings(&linter, file, source), Vec::<(u32, String)>::new(), "{file}");
    }
}

#[test]
fn checks_hermes_members_in_all_linted_scripts() {
    let linter = only(RULE, &[options()]);
    let code = "\
items.toSorted();
items?.toSorted();
items['toSorted']();
(items.toSorted)();
items.toSorted;
toSorted();
items.sort();
items[property]();
";
    let expected: Vec<_> = [1, 2, 3, 4].into_iter().map(|line| (line, format!("{RULE}/hermes"))).collect();

    for file in [UI, "scripts/order.js", "src/thing.test.tsx", "src/thing.stories.tsx"] {
        assert_eq!(findings(&linter, file, code), expected, "{file}");
        assert_eq!(messages(&linter, file, code), [HERMES; 4], "{file}");
    }
}

#[test]
fn import_rules_share_extraction_and_normalise_relative_targets() {
    let options = json!({"rules": [{
        "name": "dependencies",
        "files": ["src/features/*/components/**"],
        "imports": ["../composables/*", "/src/features/*/domain/**", "@/services", "@scope/api"],
        "except": ["../composables/allowed", "@scope/api/public"],
        "message": "Use the public dependency."
    }]});
    let linter = only(RULE, &[options]);
    let source = "\
import '../composables/internal';
import './child/../../composables/private';
import '../composables/allowed';
import '../composables/../components/allowed';
export * from '../domain/types';
import type { Thing } from '@/services/thing';
const lazy = import(`@/services/other`);
const eager = require('@/config/../services/other');
import '@scope/api/client';
import '@scope/api/public/barrel';
import '@scope/api-utils';
import '../composables/internal/nested';
import '../../../../outside';
";
    let expected: Vec<_> = [1, 2, 5, 6, 7, 8, 9].into_iter().map(|line| (line, format!("{RULE}/dependencies"))).collect();

    assert_eq!(findings(&linter, COMPONENT, source), expected);
    assert_eq!(findings(&linter, SCREEN, source), Vec::<(u32, String)>::new());
}

#[test]
fn ordered_file_globs_and_global_exemptions_control_all_entries() {
    let source = "useState(0); items.toSorted();";
    let mut config = options();
    config["rules"][0]["files"] = json!(["src/**", "!src/features/**", SCREEN]);
    config["exempt"] = json!(["src/**", format!("!{SCREEN}")]);
    let linter = only(RULE, &[config]);

    assert_eq!(messages(&linter, SCREEN, source), ["Move state into a feature composable.", HERMES]);
    assert_eq!(findings(&linter, COMPONENT, source), Vec::<(u32, String)>::new());
    assert_eq!(messages(&linter, "scripts/fixture.ts", source), [HERMES]);
}

#[test]
fn reports_named_findings_at_the_configured_severity_and_preserves_the_message() {
    let message = "  Use a composable.  ";
    let config = json!({"rules": [
        {"name": "one", "files": ["**"], "calls": ["useState"], "members": ["useState"], "message": message},
        {"name": "two", "files": ["**"], "calls": ["useState"], "message": "Second restriction."}
    ]});
    let lint_config = Lint { bundled: false, rules: [(RULE.to_owned(), json!(["warn", config]))].into(), ..Lint::default() };
    let linter = Linter::new(&lint_config).unwrap();
    let source = "React.useState(0);\n// eslint-disable-next-line boundaries/restricted-calls\nuseState(1);";
    let result = lint(&linter, SCREEN, source, true);

    assert!(result.fixed.is_none());
    assert_eq!(result.diagnostics.len(), 2);
    assert_eq!(result.diagnostics[0].rule, format!("{RULE}/one"));
    assert_eq!(result.diagnostics[0].message, message);
    assert_eq!(result.diagnostics[1].rule, format!("{RULE}/two"));
    for diagnostic in &result.diagnostics {
        assert_eq!(diagnostic.line, 1);
        assert_eq!(diagnostic.severity, Severity::Warning);
    }
}

#[test]
fn rejects_malformed_restricted_calls_options() {
    let example = options();

    for (key, invalid) in [
        ("name", json!(" ")),
        ("name", json!("hermes")),
        ("name", json!(2)),
        ("message", json!(" ")),
        ("files", json!([])),
        ("files", json!("**")),
        ("files", json!(["["])),
        ("calls", json!("useState")),
        ("members", json!([1])),
        ("imports", json!([""])),
        ("except", json!(false)),
        ("unknown", json!(true)),
    ] {
        let mut config = example.clone();
        config["rules"][0][key] = invalid;
        assert_invalid(&config);
    }
    for config in [json!({}), json!({"rules": []}), json!({"rules": [1]}), json!({"rules": false})] {
        assert_invalid(&config);
    }
}

fn assert_invalid(options: &Value) {
    let config = Lint { bundled: false, rules: [(RULE.to_owned(), json!(["error", options]))].into(), ..Lint::default() };
    let error = Linter::new(&config).err().unwrap_or_else(|| panic!("accepted {options}"));

    assert!(error.to_string().contains(RULE), "{error}");
}

#[test]
fn mobile_example_applies_to_components_screens_and_ui() {
    let docs = include_str!("../../../docs/boundaries.md");
    let (_, example) = docs.split_once("## Translate the mobile call and import restrictions").unwrap();
    let (_, example) = example.split_once("```toml\n").unwrap();
    let (example, _) = example.split_once("```").unwrap();
    let config = Config::parse(&format!("[lint]\nbundled = false\n[lint.rules]\n{example}"), Path::new("fmtkit.toml")).unwrap();
    let linter = Linter::new(&config.lint).unwrap();

    let component_source = "\
import '../../composables/state';
import '@/features/living/domain/types';
import '@/features/living/components/../api/client';
import '@/features/living/store';
import '@/services';
useQueryClient();
";
    let got = findings(&linter, "src/features/living/components/nested/Card.tsx", component_source);
    let expected: Vec<_> = (1..=5).map(|line| (line, format!("{RULE}/component-imports"))).chain([(6, format!("{RULE}/feature-hooks"))]).collect();

    assert_eq!(got, expected);
    let screen_source = "\
import '../composables/state';
import '../domain/types';
import '@/features/living/api/client';
import '../store';
import '@/services';
useMutation();
";
    let expected: Vec<_> = (2..=5).map(|line| (line, format!("{RULE}/screen-imports"))).chain([(6, format!("{RULE}/feature-hooks"))]).collect();

    assert_eq!(findings(&linter, SCREEN, screen_source), expected);
    let ui_source = "\
import '@/features/living';
import '@/services/telemetry';
import '@/stores/session';
React.useState(0);
items.toSorted();
";
    let expected: Vec<_> = (1..=3).map(|line| (line, format!("{RULE}/ui-v2-imports"))).chain([(5, format!("{RULE}/hermes-to-sorted"))]).collect();

    assert_eq!(findings(&linter, UI, ui_source), expected);
}
