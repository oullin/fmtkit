# Project graph

The project graph is an opt-in pass over every script module in the repository at once. It reads the imports between them and the packages they use, then reports:

| Check                          | Reports                                                                   |
| ------------------------------ | ------------------------------------------------------------------------- |
| `unused-file`                  | A script file no entry reaches.                                           |
| `unused-export`                | A value export nothing imports.                                           |
| `unused-type`                  | A type export nothing imports.                                            |
| `unused-enum-member`           | An enum member nothing reads.                                             |
| `unresolved-import`            | An import that resolves to no file and no package.                        |
| `circular-dependency`          | Modules that import each other when they load.                            |
| `re-export-cycle`              | Barrels that re-export from each other.                                   |
| `unused-dependency`            | A `package.json` dependency nothing uses.                                 |
| `unlisted-dependency`          | A package imported but listed in no `package.json` above the importer.    |
| `dev-dependency-in-production` | A `devDependencies` package imported, for its values, by production code. |

Each finding reports as `graph/<check>` through the usual output, so an `error` fails `fmtkit check` and `fmtkit format` with exit code 1, and a `warn` does not.

## When it runs

The pass is off unless `[graph] enabled = true`. It then runs only when a run covers the whole repository: `--all` with no paths, and the script lane selected (not `--go`). A run over changed files or named paths skips it, because a graph built from part of the repository would report everything the rest of it uses. The pass is not cached; when it is off, it costs nothing.

It walks the repository as `--all` does, following `.gitignore` and skipping `node_modules/`. Script modules are `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs` and the imports and exports of `.mdx` files. Declaration files (`.d.ts`) take part in the graph but are never reported as unused.

## Configuration

These are the defaults, with examples of the tables that have none:

```toml
[graph]
enabled = false
entry = []               # ordered globs of the files the graph starts from
ignore = []              # ordered globs of files left out of the graph
test = []                # ordered globs of test files, which may import devDependencies
tooling = []             # ordered globs of tooling files, which may import devDependencies
platforms = []           # suffixes such as "ios" for ./Button → ./Button.ios.tsx
ignore_dependencies = [] # packages never reported as unused; a trailing * matches a prefix

[graph.checks]           # a severity per check; a check left out is an error, for example:
"unused-type" = "warn"
"circular-dependency" = "off"

[[graph.exempt]]         # one check off for the files its paths match, for example:
rule = "graph/unused-export"
reason = "Read by name at runtime."
paths = ["src/plugins/**"]
```

Every key is optional and unknown keys are errors. Globs are matched against repository-relative paths as in the [`boundaries/*` rules](boundaries.md): a single `*` does not cross a `/`, a leading `!` re-includes a path, and the last matching pattern wins. A blank entry, an unknown check or severity, and an exemption for anything other than a graph check are configuration errors (exit code 2).

`[[graph.exempt]]` entries work as [lint exemptions](../README.md#lint-exemptions) do: `paths` are gitignore-style patterns and `reason` is required. An exact path that no longer exists is reported as a `graph/exempt` error, so a baseline cannot outlive the files it names. Use `[[graph.exempt]]` rather than `[[lint.exempt]]`, which accepts only lint rules.

## What counts as used

**Entries.** Files matching `entry`, and the files each `package.json` names in `main`, `module`, `browser`, `react-native`, `bin` and `exports`, are where the graph starts. Every export of an entry counts as used. Files the framework loads by convention, such as routes, configuration files and stories, belong in `entry`.

**Imports.** A named import uses that name; a namespace import, `import()`, `require()` and a side-effect import use the whole module. Type-only imports and `import("x").Name` types count as usage too. A re-export passes usage through: importing `greet` from a barrel uses `greet` where it is declared. An export the module itself refers to, such as a props type or a constant read by a function beside it, counts as used. A barrel's re-export is judged where the name is declared, not in the barrel.

**Enum members.** A member counts as read when any module reads it from the enum, by name or through an alias or barrel: `Status.Idle`, `Status["Idle"]`, or `Status.Idle` as a type. Reading the enum whole, as `Object.values(Status)`, `Status[key]` or `keyof typeof Status` do, reads every member, and so does a namespace import of its module. Writing `Status` as a type reads none. Enums the module does not export are checked too, and an exported enum nothing imports is reported once, as an `unused-export`.

**Cycles.** A cycle is reported once, at the import from the alphabetically first file to the next one in the shortest cycle through them. Type-only and dynamic imports do not form a circular dependency, because neither runs when the importer loads. A cycle made of `export … from` statements is reported as a `re-export-cycle` and not again as a circular dependency.

**Dependencies.** A package counts as used by the nearest `package.json` at or above the importer, and by every one above it, when:

- a module imports it or one of its subpaths (`zod/mini`);
- a `tooling` file names it, or one of its subpaths, in a string, as configuration names plugins and presets;
- a stylesheet names it in `@import` or `@plugin`;
- a `tsconfig.json` names it in `extends` or `compilerOptions.types`;
- a `package.json` script runs it by name or by one of the commands its installed `bin` declares;
- it is the `@types/` package of a used package;
- it is a `peerDependencies` entry or matches `ignore_dependencies`.

A module may import its own package by name. Packages a `declare module "x"` names are not reported as unlisted. Test and tooling files may import `devDependencies`, and so may type-only imports.

## Resolution

An import resolves, in order, through:

1. a relative path (`./x`, `../x`) or a root-relative one (`/x`);
2. `node:` builtins and the bare names of Node.js builtins (`fs`, `path/posix`);
3. `#` subpaths from the nearest `package.json` `imports` field;
4. the nearest `tsconfig.json` `paths` (longest prefix first) and `baseUrl`, following its `extends` chain into the repository or `node_modules`;
5. a package name, which needs no installed copy.

A path resolves to the file itself, its TypeScript twin when it is spelt `.js`, `.jsx`, `.mjs` or `.cjs`, the first of `.ts`, `.tsx`, `.mts`, `.cts`, `.d.ts`, `.js`, `.jsx`, `.mjs`, `.cjs` and `.json` that exists, a local package's `package.json` entry, or the directory's `index`. Platform variants (`Button.ios.tsx`, `Button.web.tsx`) beside a match are all reached. An import of a file the walk ignores, such as generated code, resolves without joining the graph. Specifiers with any other scheme, such as `virtual:x` or `https:`, are not followed.

## Example: an Expo app

This configuration covers an Expo Router app with React Native and web Storybook, Vitest and a few scripts. It reports what Fallow reports for the same repository.

```toml
[graph]
enabled = true
entry = [
	"src/app/**",
	"app.config.ts",
	"metro.config.js",
	"react-native.config.js",
	"eslint.config.js",
	"commitlint.config.mjs",
	"vitest.config.mts",
	"vitest.contract.config.mts",
	".rnstorybook-v2/index.tsx",
	".rnstorybook-v2/main.ts",
	".rnstorybook-v2/preview.tsx",
	".rnstorybook-v2/stories/**/*.stories.tsx",
	".storybook-v2/main.ts",
	".storybook-v2/preview.tsx",
	".storybook-v2/manager.ts",
	".storybook-v2/stories/**/*.mdx",
	".storybook-v2/playground/runtime.tsx",
	"src/features/networkInspector/hooks/__mocks__/useShareCall.ts",
	"src/features/handover/hooks/__mocks__/*.ts",
	"**/*.test.{ts,tsx,mts}",
	"test/*.ts",
	"scripts/**",
]
ignore = [
	".expo/**",
	"dist/**",
	"dist-storybook/**",
	"dist-storybook-v2/**",
	".storybook-v2/playground/generated/**",
	"ios/**",
	"android/**",
	"docs/**",
	"src/config/uniwind-types.d.ts",
	".agents/**",
	".claude/**",
	".shared/**",
]
test = ["**/*.test.{ts,tsx,mts}", "test/**", "contract/**", "**/__mocks__/**", "vitest*.config.mts"]
tooling = [
	"scripts/**",
	".rnstorybook-v2/**",
	".storybook-v2/**",
	"**/*.stories.tsx",
	"**/*.storybook.tsx",
	"app.config.ts",
	"metro.config.js",
	"react-native.config.js",
	"eslint.config.js",
	"commitlint.config.mjs",
]
platforms = ["ios", "native", "web"]
# Loaded by Expo config plugins, native autolinking or Git hooks, never imported.
ignore_dependencies = [
	"@config-plugins/react-native-branch",
	"expo-build-properties",
	"expo-dev-client",
	"expo-splash-screen",
	"expo-linking",
	"react-native-web",
	"@react-native-community/slider",
	"@react-native-community/datetimepicker",
	"@storybook/addon-ondevice-actions",
	"@storybook/addon-ondevice-controls",
	"@storybook/addon-a11y",
	"@commitlint/cli",
	"yaml",
]

[[graph.exempt]]
rule = "graph/unresolved-import"
reason = "Storybook generates storybook.requires.ts before it starts."
paths = [".rnstorybook-v2/index.tsx"]
```

The Rust side knows nothing about Expo, Storybook or Vitest: routes, configuration files and stories are entries, their packages are tooling, and the packages only native builds load are listed in `ignore_dependencies`.

## Translating a Fallow configuration

Every setting the mobile app's `.fallowrc.json` uses, and where it goes:

| Fallow                                                                           | fmtkit                                                                                                                                                               |
| -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `entry`                                                                          | `[graph] entry`                                                                                                                                                      |
| `framework[].entryPoints`, `configPatterns`                                      | `[graph] entry`; the configuration files also go in `tooling`, so their plugin and preset strings count as dependency use                                            |
| `framework[].entryPointRole = "support"`                                         | `[graph] tooling`                                                                                                                                                    |
| `framework[].entryPointRole = "test"`                                            | `[graph] test`                                                                                                                                                       |
| `framework[].toolingDependencies`                                                | `[graph] ignore_dependencies`                                                                                                                                        |
| `framework[].usedExports`                                                        | `[[graph.exempt]]` with `rule = "graph/unused-export"` and the file in `paths`. Not needed for `EmbeddedWebView`: fmtkit reaches every platform variant of an import |
| `framework[].enablers`                                                           | none: entry and tooling globs always apply                                                                                                                           |
| `ignorePatterns`, including `!` re-includes                                      | `[graph] ignore`, ordered, last match wins; the walk already skips `.gitignore`d files                                                                               |
| `rules.unused-files`                                                             | `[graph.checks] "unused-file"`                                                                                                                                       |
| `rules.unused-exports`                                                           | `"unused-export"`                                                                                                                                                    |
| `rules.unused-types`                                                             | `"unused-type"`                                                                                                                                                      |
| `rules.unused-enum-members`                                                      | `"unused-enum-member"`                                                                                                                                               |
| `rules.unused-dependencies`, `-dev-`, `-optional-`                               | `"unused-dependency"`, one check for every section; the message names the section                                                                                    |
| `rules.unresolved-imports`                                                       | `"unresolved-import"`; Fallow's `ignoreUnresolvedImports` becomes a `[[graph.exempt]]`                                                                               |
| `rules.unlisted-dependencies`                                                    | `"unlisted-dependency"`                                                                                                                                              |
| `rules.circular-dependencies`                                                    | `"circular-dependency"`                                                                                                                                              |
| `rules.re-export-cycle`                                                          | `"re-export-cycle"`                                                                                                                                                  |
| `rules.dev-dependencies-in-production`                                           | `"dev-dependency-in-production"`                                                                                                                                     |
| `rules.complexity-cognitive`, `health.maxCognitive`                              | `[complexity] cognitive`; `health.ignore` becomes `[[complexity.allow]]` entries or `[files] exclude`                                                                |
| `rules.complexity-cyclomatic = "off"`                                            | `[complexity] cyclomatic = 0`                                                                                                                                        |
| `rules.complexity-crap`, `boundary-violation`, `policy-violation` set to `"off"` | nothing to translate; the [`boundaries/*` rules](boundaries.md) cover boundaries when wanted                                                                         |
| `failOnParseError`                                                               | always on: a file that does not parse fails `fmtkit check`                                                                                                           |
| `audit.gate = "new-only"`, `audit.css = false`                                   | none: the pass judges the whole repository, so a clean baseline is the gate                                                                                          |
| `rules.unused-class-members`, `unused-component-props`, `duplicate-exports`      | not checked; see below                                                                                                                                               |
| `health.maxUnitSize`, `thresholdOverrides`, `duplicates`                         | not checked; see below                                                                                                                                               |

In December 2026, on the mobile app, the example configuration above reports what Fallow 3.34.0 reports, plus two members of an unexported enum that Fallow skips because it checks exported enums only.

## Not covered

Unused class members and React props, the same name exported from several modules, function length, and duplicated code are not checked. Fallow reported no unused class members or duplicate exports on the mobile app when it moved; keep a separate duplication check if the repository needs one.
