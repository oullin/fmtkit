mod support;

use std::path::Path;

use fmtkit_config::{Config, Lint};
use fmtkit_lint::Linter;
use serde_json::{Value, json};
use support::{lint, messages, only};

const RULE: &str = "boundaries/layers";
const LIVING: &str = "src/features/living/screen.tsx";

fn options() -> Value {
    json!({
        "elements": [
            {"name": "feature", "pattern": "src/features/{feature}"},
            {"name": "navigation", "pattern": "src/navigation"},
            {"name": "ui", "pattern": "src/shared/ui-v2"},
        ],
        "categories": {"route-config": "src/navigation/*/routes.ts"},
        "policies": [
            {"from": ["feature"], "to": "feature", "features": ["documents", "visitBooking"]},
            {"from": "feature", "to": ["navigation"], "category": "route-config"},
            {"from": "feature", "to": "ui", "kind": "type-only"},
            {"from": "navigation", "to": "ui", "kind": "runtime"},
        ],
        "aliases": {"@/": "src/", "@/routes/": "src/navigation/"},
        "default": "disallow",
    })
}

#[test]
fn reports_unknown_files_with_ordered_includes_and_exemptions() {
    let mut config = options();
    config["include"] = json!(["src/**", "!src/generated/**", "src/generated/manual/**"]);
    config["exempt"] = json!(["src/misc/**", "!src/misc/checked.ts"]);
    let linter = only(RULE, &[config]);

    for file in ["src/misc/checked.ts", "src/generated/manual/mod.ts", "src/features/stray.ts"] {
        let result = lint(&linter, file, "", true);

        assert_eq!(result.diagnostics.len(), 1, "{file}");
        assert_eq!(result.diagnostics[0].rule, RULE);
        assert_eq!(result.diagnostics[0].line, 1);
        assert_eq!(result.diagnostics[0].message, format!("{file} matches no configured layer"));
        assert!(result.fixed.is_none());
    }
    for file in ["tool.ts", "src/misc/skipped.ts", "src/generated/skipped.ts", "src/misc/checked.js", "src/unknown.d.ts", LIVING] {
        assert!(messages(&linter, file, "").is_empty(), "{file}");
    }
}

#[test]
fn checks_aliases_and_relative_targets_against_captured_features() {
    let mut config = options();
    config["policies"].as_array_mut().unwrap().push(json!({"from": "feature", "to": "feature"}));
    let linter = only(RULE, &[config]);
    let result = lint(
        &linter,
        LIVING,
        r"
import '@/features/inbox';
import '@/features/documents';
import '@/features/visitBooking/./view';
import './utils';
import '../living/../living/utils';
import '../auth';
import '@/features/documents-old';
import '@/routes/main/routes';
import '@/routes/main/stack';
import 'react';
import '@react-navigation/native';
import '../../../tool';
import '../../../../outside';
import '@/unknown';
",
        false,
    );
    let findings: Vec<_> = result.diagnostics.iter().map(|diagnostic| (diagnostic.line - 1, diagnostic.message.as_str())).collect();

    assert_eq!(
        findings,
        [
            (1, "feature \"living\" may not import feature \"inbox\""),
            (6, "feature \"living\" may not import feature \"auth\""),
            (7, "feature \"living\" may not import feature \"documents-old\""),
            (9, "feature \"living\" may not import navigation"),
            (14, "feature \"living\" may not import \"src/unknown\": target matches no configured layer"),
        ]
    );
}

#[test]
fn checks_runtime_and_type_only_specifiers_independently() {
    let linter = only(RULE, &[options()]);
    let code = "import type { A } from '@/shared/ui-v2';
import { type B, type C } from '@/shared/ui-v2';
import { type D, E } from '@/shared/ui-v2';
import {} from '@/shared/ui-v2';
import '@/shared/ui-v2';
export type { F } from '@/shared/ui-v2';
export { type G } from '@/shared/ui-v2';
export { type H, I } from '@/shared/ui-v2';
export type * from '@/shared/ui-v2';
export * from '@/shared/ui-v2';
export {} from '@/shared/ui-v2';
const lazy = import(`@/shared/ui-v2`);
const sync = require('@/shared/ui-v2');
import type J = require('@/shared/ui-v2');
import K = require('@/shared/ui-v2');
type TypeQuery = import('@/shared/ui-v2').Type;
";
    let result = lint(&linter, LIVING, code, false);
    let lines: Vec<_> = result.diagnostics.iter().map(|diagnostic| diagnostic.line).collect();

    assert_eq!(lines, [3, 4, 5, 8, 10, 11, 12, 13, 15]);
    assert_eq!(messages(&linter, "src/navigation/main/routes.ts", code).len(), 6);
}

#[test]
fn category_targets_accept_literal_and_extensionless_paths() {
    let linter = only(RULE, &[options()]);

    assert_eq!(messages(&linter, LIVING, "export * from '@/navigation/main/routes.ts'; export * from '../../navigation/main/routes';"), Vec::<String>::new());
    for module in ["@/navigation/main/routes.tsx", "@/navigation/main/not-routes", "@/navigation/main/nested/routes", "@/navigation/main/routes/private"] {
        assert_eq!(messages(&linter, LIVING, &format!("import '{module}';")), ["feature \"living\" may not import navigation"]);
    }
}

#[test]
fn first_element_wins_and_custom_messages_cover_both_findings() {
    let mut config = options();
    config["elements"].as_array_mut().unwrap().push(json!({"name": "shared", "pattern": "src/shared"}));
    config["message"] = json!("Check this dependency.");
    let linter = only(RULE, &[config]);

    assert_eq!(messages(&linter, "src/misc.ts", ""), ["Check this dependency."]);
    assert_eq!(messages(&linter, LIVING, "import '@/shared/ui-v2';"), ["Check this dependency."]);
    assert_eq!(messages(&linter, LIVING, "import type { X } from '@/shared/ui-v2';"), Vec::<String>::new());
}

#[test]
fn rejects_malformed_layer_options() {
    let original = options();

    for (key, invalid) in [
        ("elements", json!("src/**")),
        ("elements", json!([])),
        ("elements", json!([10])),
        ("elements", json!([{"name": "", "pattern": "src"}])),
        ("elements", json!([{"name": "app", "pattern": "src/**/{feature}"}])),
        ("elements", json!([{"name": "app", "pattern": "src/{feature}/{feature}"}])),
        ("elements", json!([{"name": "app", "pattern": "src/{feature}.ts"}])),
        ("elements", json!([{"name": "app", "pattern": "!src/**"}])),
        ("elements", json!([{"name": "app", "pattern": "src/" }])),
        ("elements", json!([{"name": "app", "pattern": "src/[" }])),
        ("elements", json!([{"name": "app", "pattern": "src", "unknown": true}])),
        ("elements", json!([{"name": "app", "pattern": "src"}, {"name": "app", "pattern": "lib"}])),
        ("categories", json!([])),
        ("categories", json!({"route-config": false})),
        ("categories", json!({"route-config": "src/["})),
        ("aliases", json!({"@": "src/"})),
        ("aliases", json!({"@/": "/src/"})),
        ("aliases", json!({"@/": "src"})),
        ("policies", json!([{"from": "feature", "to": "ui", "category": "missing"}])),
        ("policies", json!([{"from": "feature", "to": "missing"}])),
        ("policies", json!([{"from": [], "to": "ui"}])),
        ("policies", json!([{"to": "ui"}])),
        ("policies", json!([{"from": "feature", "to": "ui", "kind": false}])),
        ("policies", json!([{"from": "feature", "to": "ui", "features": [""]}])),
        ("default", json!("allow")),
        ("include", json!("src/**")),
        ("message", json!(" ")),
    ] {
        let mut config = original.clone();
        config[key] = invalid;

        let lint = Lint { bundled: false, rules: [(RULE.to_owned(), json!(["error", config]))].into(), ..Lint::default() };

        assert!(Linter::new(&lint).is_err(), "accepted {key}: {}", config[key]);
    }
}

#[test]
fn mobile_example_loads_as_fmtkit_configuration() {
    let docs = include_str!("../../../docs/boundaries.md");
    let (_, example) = docs.split_once("## Translate the mobile layer policy").unwrap();
    let (_, example) = example.split_once("```toml\n").unwrap();
    let (example, _) = example.split_once("```").unwrap();
    let config = Config::parse(&format!("[lint]\nbundled = false\n[lint.rules]\n{example}"), Path::new("fmtkit.toml")).unwrap();
    let linter = Linter::new(&config.lint).unwrap();

    assert_eq!(messages(&linter, LIVING, "import '@/features/documents'; import '@/navigation/preHandover/routes';"), Vec::<String>::new());
    assert_eq!(messages(&linter, LIVING, "import '@/features/auth';"), ["feature \"living\" may not import feature \"auth\""]);
}
