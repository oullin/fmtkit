//! The project-graph pass over small repositories written to a temporary
//! directory: each check fails on a bad graph and passes on a good one.

use std::path::Path;

use fmtkit_config::{Exemption, Graph as Settings};
use fmtkit_core::Severity;
use fmtkit_lint::graph::Graph;

fn write(root: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = root.join(rel);

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn settings(entry: &[&str]) -> Settings {
    Settings { enabled: true, entry: entry.iter().map(|glob| (*glob).to_owned()).collect(), ..Settings::default() }
}

/// `(rule, file, line, message)` for every finding.
fn analyse(settings: &Settings, files: &[(&str, &str)]) -> Vec<(String, String, u32, String)> {
    let dir = tempfile::tempdir().unwrap();

    write(dir.path(), files);

    Graph::new(settings)
        .unwrap()
        .analyse(dir.path())
        .into_iter()
        .map(|diagnostic| (diagnostic.rule, diagnostic.file, diagnostic.line, diagnostic.message))
        .collect()
}

fn rules(findings: &[(String, String, u32, String)]) -> Vec<(&str, &str)> {
    findings.iter().map(|(rule, file, ..)| (rule.as_str(), file.as_str())).collect()
}

const PACKAGE: &str = r##"{
  "name": "app",
  "main": "index.js",
  "scripts": { "check": "tsc --noEmit && vitest run" },
  "imports": { "#internal/*": "./src/internal/*.ts" },
  "dependencies": { "react": "19.0.0", "zod": "4.0.0" },
  "devDependencies": { "@types/react": "19.0.0", "@types/node": "24.0.0", "typescript": "6.0.0", "vitest": "5.0.0" }
}
"##;

const TSCONFIG: &str = r#"{
  // Comments and trailing commas, as tsconfig.json allows.
  "extends": "./tsconfig.base.json",
  "compilerOptions": {
    "paths": { "@/*": ["./src/*"], },
  },
}
"#;

/// A graph where every check passes: alias, relative, index, extension-less,
/// `.js` for `.ts`, platform, subpath and package imports, type-only usage,
/// barrels, MDX, dynamic imports and `require`.
fn good() -> Vec<(&'static str, &'static str)> {
    vec![
        ("package.json", PACKAGE),
        ("node_modules/typescript/package.json", "{ \"name\": \"typescript\", \"bin\": { \"tsc\": \"bin/tsc\" } }\n"),
        ("tsconfig.json", TSCONFIG),
        ("tsconfig.base.json", "{ \"compilerOptions\": { \"strict\": true /* inherited */ } }\n"),
        ("index.js", "require('./src/app/index');\n"),
        (
            "src/app/index.tsx",
            "import { useState } from 'react';\nimport { readFile } from 'node:fs';\nimport { join } from 'path';\nimport { z } from 'zod/mini';\nimport { greet, type Name } from '@/lib';\nimport { Button } from '../ui/Button';\nimport { secret } from '#internal/secret';\nimport { later } from './later.js';\n\nexport default function App(name: Name) {\n\tconst loaded = import('./lazy');\n\n\treturn [useState, readFile, join, z, greet(name), Button, secret, later, loaded];\n}\n",
        ),
        ("src/app/later.ts", "export const later = 1;\n"),
        ("src/app/lazy.ts", "export const lazy = 1;\nexport const unusedButDynamic = 2;\n"),
        ("src/lib/index.ts", "export { greet } from './greet';\nexport type * from './types';\n"),
        ("src/lib/greet.ts", "import type { Name } from './types';\n\nexport function greet(name: Name) {\n\treturn name;\n}\n"),
        ("src/lib/types.ts", "export type Name = string;\n"),
        ("src/ui/Button.tsx", "export const Button = 'native';\n"),
        ("src/ui/Button.web.tsx", "export const Button = 'web';\n"),
        ("src/internal/secret.ts", "export const secret = 1;\n"),
        ("src/app/index.test.ts", "import { describe } from 'vitest';\n\ndescribe('app', () => {});\n"),
        ("docs/Intro.mdx", "import { greet } from '../src/lib';\n\n# Intro\n\n<p>{greet('x')}</p>\n"),
        ("dist/bundle.js", "import missing from './nowhere';\n"),
        (".gitignore", "dist/\n"),
    ]
}

fn good_settings() -> Settings {
    Settings { platforms: vec!["web".into()], test: vec!["**/*.test.ts".into()], ..settings(&["src/app/**", "docs/**/*.mdx"]) }
}

#[test]
fn a_clean_graph_reports_nothing() {
    assert_eq!(analyse(&good_settings(), &good()), Vec::new());
}

#[test]
fn reports_files_no_entry_reaches_and_exports_nothing_imports() {
    let mut files = good();

    files.push(("src/orphan.ts", "export const orphan = 1;\n"));
    files.push(("src/lib/extra.ts", "export const used = 1;\nexport const spare = 2;\nexport interface Spare {}\nexport { Spare as Alias };\n"));
    files.push(("src/app/extra.ts", "import { used } from '@/lib/extra';\n\nexport default used;\n"));

    let findings = analyse(&good_settings(), &files);

    assert_eq!(
        findings,
        vec![
            ("graph/unused-export".into(), "src/lib/extra.ts".into(), 2, "export \"spare\" is never imported".into()),
            ("graph/unused-type".into(), "src/lib/extra.ts".into(), 3, "exported type \"Spare\" is never imported".into()),
            ("graph/unused-type".into(), "src/lib/extra.ts".into(), 4, "exported type \"Alias\" is never imported".into()),
            ("graph/unused-file".into(), "src/orphan.ts".into(), 0, "file is not reachable from any entry".into()),
        ]
    );
}

#[test]
fn exports_their_own_module_uses_and_re_exports_are_not_reported() {
    let mut files = good();

    files.push(("src/lib/card.tsx", "export type CardProps = { title: string };\nexport const width = 2;\nexport const unused = 3;\nexport function Card(props: CardProps) {\n\treturn [props.title, width];\n}\n"));
    files.push(("src/lib/barrel.ts", "export { Card, unused as spare } from './card';\n"));
    files.push(("src/app/card.ts", "import { Card } from '@/lib/barrel';\n\nexport default Card;\n"));

    assert_eq!(
        analyse(&good_settings(), &files),
        vec![("graph/unused-export".into(), "src/lib/card.tsx".into(), 3, "export \"unused\" is never imported".into())],
        "a type or value the module itself uses is surface, and a barrel's unused re-export is judged at its source"
    );
}

#[test]
fn tooling_strings_and_stylesheets_use_packages() {
    let files = [
        (
            "package.json",
            "{\n  \"name\": \"x\",\n  \"devDependencies\": {\n    \"preset\": \"1\",\n    \"@scope/plugin\": \"1\",\n    \"tailwindcss\": \"1\",\n    \"typography\": \"1\",\n    \"unused\": \"1\"\n  }\n}\n",
        ),
        ("main.ts", "import './global.css';\n\nexport default 'production code names unused';\n"),
        ("global.css", "@import \"tailwindcss\";\n@import url('./local.css');\n@plugin 'typography/extra';\n@import 'https://example.com/a.css';\n"),
        ("tool.config.js", "export default { extends: ['preset'], plugins: [['@scope/plugin/sub', {}]] };\n"),
    ];
    let settings = Settings { tooling: vec!["*.config.js".into()], ..settings(&["main.ts", "*.config.js"]) };

    assert_eq!(
        analyse(&settings, &files),
        vec![("graph/unused-dependency".into(), "package.json".into(), 8, "\"unused\" in devDependencies is never imported".into())]
    );
}

#[test]
fn reports_imports_that_resolve_to_nothing() {
    let mut files = good();

    files.push(("src/app/broken.ts", "import '@/missing';\nimport './gone';\nimport '#internal/absent';\nimport 'node:';\nimport 'virtual:skipped';\n"));

    let findings = analyse(&good_settings(), &files);

    assert_eq!(
        findings.iter().map(|(rule, _, line, message)| (rule.as_str(), *line, message.as_str())).collect::<Vec<_>>(),
        vec![
            ("graph/unresolved-import", 1, "cannot resolve \"@/missing\""),
            ("graph/unresolved-import", 2, "cannot resolve \"./gone\""),
            ("graph/unresolved-import", 3, "cannot resolve \"#internal/absent\""),
            ("graph/unresolved-import", 4, "cannot resolve \"node:\""),
        ]
    );
}

#[test]
fn reports_import_cycles_but_not_type_only_or_lazy_ones() {
    let mut files = good();

    files.push(("src/app/a.ts", "import { b } from './b';\n\nexport const a = b;\n"));
    files.push(("src/app/b.ts", "import { c } from './c';\n\nexport const b = c;\n"));
    files.push(("src/app/c.ts", "import { a } from './a';\n\nexport const c = () => a;\n"));
    files.push(("src/app/typed.ts", "import type { Other } from './other';\n\nexport type Typed = Other;\n"));
    files.push(("src/app/other.ts", "import type { Typed } from './typed';\n\nexport type Other = Typed | 1;\nexport const lazy = () => import('./other');\n"));

    let findings = analyse(&good_settings(), &files);

    assert_eq!(
        findings,
        vec![(
            "graph/circular-dependency".into(),
            "src/app/a.ts".into(),
            1,
            "circular dependency: src/app/a.ts → src/app/b.ts → src/app/c.ts → src/app/a.ts".into()
        )]
    );
}

#[test]
fn reports_re_export_cycles_once() {
    let mut files = good();

    files.push(("src/app/barrel.ts", "export * from './left';\n"));
    files.push(("src/app/left.ts", "export * from './barrel';\nexport const left = 1;\n"));
    files.push(("src/app/use.ts", "import { left } from './barrel';\n\nexport default left;\n"));

    let findings = analyse(&good_settings(), &files);

    assert_eq!(
        findings,
        vec![(
            "graph/re-export-cycle".into(),
            "src/app/barrel.ts".into(),
            1,
            "re-export cycle: src/app/barrel.ts → src/app/left.ts → src/app/barrel.ts".into()
        )]
    );
}

#[test]
fn reports_unlisted_and_dev_only_dependencies() {
    let mut files = good();

    files.push(("src/app/deps.ts", "import { x } from 'left-pad';\nimport { vi } from 'vitest';\nimport type { Mock } from 'vitest';\nimport 'ambient-module';\n\nexport default [x, vi] as Mock;\n"));
    files.push(("src/types.d.ts", "declare module 'ambient-module';\n"));
    files.push(("scripts/build.mjs", "import { run } from 'vitest';\n\nrun();\n"));

    let settings =
        Settings { tooling: vec!["scripts/**".into()], entry: vec!["src/app/**".into(), "docs/**/*.mdx".into(), "scripts/*.mjs".into()], ..good_settings() };
    let findings = analyse(&settings, &files);

    assert_eq!(
        findings,
        vec![
            ("graph/unlisted-dependency".into(), "src/app/deps.ts".into(), 1, "\"left-pad\" is imported but not listed in package.json".into()),
            ("graph/dev-dependency-in-production".into(), "src/app/deps.ts".into(), 2, "\"vitest\" is a devDependency imported from production code".into()),
        ]
    );
}

#[test]
fn reports_dependencies_nothing_uses() {
    let files = [
        (
            "package.json",
            "{\n  \"name\": \"x\",\n  \"scripts\": { \"build\": \"tool-bin run && other\" },\n  \"dependencies\": {\n    \"used\": \"1\",\n    \"lonely\": \"1\"\n  },\n  \"devDependencies\": {\n    \"@types/lonely-types\": \"1\",\n    \"tool\": \"1\",\n    \"other\": \"1\"\n  },\n  \"optionalDependencies\": { \"opt\": \"1\" },\n  \"peerDependencies\": { \"peer\": \"1\" }\n}\n",
        ),
        ("node_modules/tool/package.json", "{ \"name\": \"tool\", \"bin\": \"cli.js\" }\n"),
        ("node_modules/@scope/tool/package.json", "{ \"name\": \"@scope/tool\", \"bin\": { \"tool-bin\": \"cli.js\" } }\n"),
        ("main.ts", "import { used } from 'used';\n\nexport default used;\n"),
    ];

    assert_eq!(
        analyse(&settings(&["main.ts"]), &files),
        vec![
            ("graph/unused-dependency".into(), "package.json".into(), 6, "\"lonely\" in dependencies is never imported".into()),
            ("graph/unused-dependency".into(), "package.json".into(), 9, "\"@types/lonely-types\" in devDependencies is never imported".into()),
            ("graph/unused-dependency".into(), "package.json".into(), 10, "\"tool\" in devDependencies is never imported".into()),
            ("graph/unused-dependency".into(), "package.json".into(), 13, "\"opt\" in optionalDependencies is never imported".into()),
        ],
        "a package is used through its own name or its installed bins in a script"
    );

    let ignored = Settings { ignore_dependencies: vec!["lonely*".into(), "@types/*".into(), "tool".into(), "opt".into()], ..settings(&["main.ts"]) };

    assert_eq!(analyse(&ignored, &files), Vec::new());
}

#[test]
fn severities_exemptions_and_ignores_apply() {
    let mut files = good();

    files.push(("src/orphan.ts", "export const orphan = 1;\n"));
    files.push(("src/generated/icons.ts", "export const icon = 1;\n"));

    let exempt =
        |paths: &[&str]| Exemption { rule: "graph/unused-file".into(), reason: "baseline".into(), paths: paths.iter().map(|p| (*p).to_owned()).collect() };
    let base = Settings { ignore: vec!["src/generated/**".into()], ..good_settings() };

    let warned = Settings { checks: [("unused-file".to_owned(), "warn".to_owned())].into(), ..base.clone() };
    let dir = tempfile::tempdir().unwrap();

    write(dir.path(), &files);

    let diagnostics = Graph::new(&warned).unwrap().analyse(dir.path());

    assert_eq!(diagnostics.iter().map(|d| (d.file.as_str(), d.severity)).collect::<Vec<_>>(), vec![("src/orphan.ts", Severity::Warning)]);

    let off = Settings { checks: [("unused-file".to_owned(), "off".to_owned())].into(), ..base.clone() };

    assert_eq!(Graph::new(&off).unwrap().analyse(dir.path()), []);

    let exempted = Settings { exempt: vec![exempt(&["src/orphan.ts", "src/removed.ts"])], ..base };
    let diagnostics = Graph::new(&exempted).unwrap().analyse(dir.path());

    assert_eq!(
        diagnostics.iter().map(|d| (d.rule.as_str(), d.file.as_str())).collect::<Vec<_>>(),
        vec![("graph/exempt", "src/removed.ts")],
        "a stale exact path is reported so the list only shrinks"
    );
}

#[test]
fn bad_globs_are_errors() {
    let error = |settings: Settings| Graph::new(&settings).err().map(|error| error.to_string()).unwrap_or_default();

    assert!(error(Settings { ignore: vec!["a/[".into()], ..Settings::default() }).contains("graph.ignore"));
    assert!(error(Settings { test: vec!["{".into()], ..Settings::default() }).contains("graph.test"));
    assert!(error(Settings { tooling: vec!["[".into()], ..Settings::default() }).contains("graph.tooling"));
}

#[test]
fn negated_globs_re_include() {
    let files = [
        ("package.json", "{ \"name\": \"x\" }\n"),
        ("entry.ts", "import './gen/kept';\nimport './gen/dropped';\n"),
        ("gen/kept.ts", "export const spare = 1;\n"),
        ("gen/dropped.ts", "export const spare = 1;\n"),
        ("gen/orphan.ts", "export {};\n"),
    ];
    let settings = Settings { ignore: vec!["gen/**".into(), "!gen/kept.ts".into()], ..settings(&["entry.ts"]) };

    assert_eq!(rules(&analyse(&settings, &files)), vec![("graph/unused-export", "gen/kept.ts")], "an ignored file is neither reported nor unresolved");
}

#[test]
fn base_url_and_scoped_types_resolve() {
    let files = [
        (
            "package.json",
            "{ \"name\": \"x\", \"dependencies\": { \"@scope/pkg\": \"1\" }, \"devDependencies\": { \"@types/scope__pkg\": \"1\", \"expo\": \"1\" } }\n",
        ),
        ("tsconfig.json", "{ \"extends\": \"expo/tsconfig.base\", \"compilerOptions\": { \"baseUrl\": \"src\" } }\n"),
        ("src/main.ts", "import { helper } from 'utils/helper';\nimport '@scope/pkg/sub';\n\nexport default helper;\n"),
        ("src/utils/helper.ts", "export const helper = 1;\n"),
    ];

    assert_eq!(analyse(&settings(&["src/main.ts"]), &files), Vec::new());
}

#[test]
fn local_packages_resolve_through_their_manifest() {
    let files = [
        ("package.json", "{ \"name\": \"x\" }\n"),
        ("main.ts", "import { weather } from './modules/weather';\nimport { other } from './modules/other';\n\nexport default [weather, other];\n"),
        ("modules/weather/package.json", "{ \"name\": \"weather\", \"main\": \"src/index\" }\n"),
        ("modules/weather/src/index.ts", "export const weather = 1;\n"),
        ("modules/other/index.ts", "export const other = 1;\n"),
    ];

    assert_eq!(analyse(&settings(&["main.ts"]), &files), Vec::new());
}

#[test]
fn reports_enum_members_nothing_reads() {
    let mut files = good();

    files.push((
        "src/lib/status.ts",
        "export enum Status {\n\tIdle,\n\tBusy,\n\t'Done' = 3,\n\tSpare,\n}\n\nexport const enum Local {\n\tA,\n\tB,\n}\n\nexport function isIdle(value: Status) {\n\treturn value === Status.Idle || value === Local.A;\n}\n",
    ));
    files.push(("src/lib/kinds.ts", "export enum Kind {\n\tOne,\n\tTwo,\n}\n\nexport enum Never {\n\tX,\n}\n"));
    files.push(("src/lib/whole.ts", "export enum Whole {\n\tA,\n\tB,\n}\n"));
    files.push((
        "src/lib/enums.ts",
        "export * from './status';\nexport { Kind as Sort } from './kinds';\nimport { Whole } from './whole';\nexport { Whole };\n",
    ));
    files.push((
        "src/app/enums.ts",
        "import { Status, Sort, Whole, isIdle } from '@/lib/enums';\n\ntype Busy = Status.Busy;\n\nexport default [isIdle, Status['Done'], Sort.One, Object.values(Whole)] as unknown as Busy;\n",
    ));

    assert_eq!(
        analyse(&good_settings(), &files),
        vec![
            ("graph/unused-enum-member".into(), "src/lib/kinds.ts".into(), 3, "enum member \"Kind.Two\" is never read".into()),
            ("graph/unused-export".into(), "src/lib/kinds.ts".into(), 6, "export \"Never\" is never imported".into()),
            ("graph/unused-enum-member".into(), "src/lib/status.ts".into(), 5, "enum member \"Status.Spare\" is never read".into()),
            ("graph/unused-enum-member".into(), "src/lib/status.ts".into(), 10, "enum member \"Local.B\" is never read".into()),
        ],
        "members read through barrels, aliases, types, string keys and the declaring module count; reading the enum whole uses every member"
    );
}
