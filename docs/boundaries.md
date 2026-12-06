# TypeScript boundary rules

The native `boundaries/*` rules port the single-file checks from Omniyat's `oc verify boundaries`, and from the Collections domain checks that `oc verify` runs as a plugin. All rules are off in the bundled policy. Enable them under `[lint.rules]` in `fmtkit.toml`.

## Rules

| Rule                                 | Refuses                                                                                                                                                                                                                                                                                             |
| ------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `boundaries/exported-class-count`    | More than one top-level exported class declaration outside a path ending in `/index.ts`. Reports once, at the second class, with the total. Default-exported classes count. Local classes, class expressions, re-exports, and classes inside namespaces do not.                                     |
| `boundaries/barrel-only`             | The first statement other than an import or export in a path ending in `/index.ts`. Exported declarations such as `export const`, classes, and functions are refused. Re-exports, `export default expression`, and `export = expression` are accepted. Directives and empty statements are refused. |
| `boundaries/relative-module`         | Module specifiers beginning with `./` or `../`.                                                                                                                                                                                                                                                     |
| `boundaries/reserved-internal-name`  | Each configured name appearing as a case-insensitive substring of the repository-relative path or an identifier. String contents, quoted property keys, comments, and private identifiers do not count.                                                                                             |
| `boundaries/dynamic-property-access` | Calls to `Reflect.get` and `Reflect.set`, including optional calls. Computed properties such as `Reflect['get']`, other reflection methods, and ordinary element access are accepted.                                                                                                               |
| `boundaries/explicit-any`            | Every explicit `any` type keyword. `unknown` and text containing the word are accepted.                                                                                                                                                                                                             |
| `boundaries/runtime-typeof`          | Runtime `typeof` expressions. Type queries such as `type Value = typeof value` are accepted.                                                                                                                                                                                                        |
| `boundaries/zod-infer`               | Type references to exactly `z.infer`, `z.input`, or `z.output`, and declaration-level type-only named imports whose imported or local name is `infer`, from any module. Inline `import { type infer }` and namespace imports are accepted.                                                          |
| `boundaries/nullable-union`          | Each union with a direct `null` or `undefined` member. A lone nullish type, a parenthesised member such as `string \| (null)`, and nullish types inside objects are accepted. Nested unions are checked separately.                                                                                 |
| `boundaries/reserved-specifier`      | Imports matching a configured module prefix outside its allowed files, unless the module matches an exception.                                                                                                                                                                                      |
| `boundaries/contracts-segment`       | Imports in a file under a configured contracts segment, unless the module names a `contracts` folder or is an allowed module. Test files may also import the configured test modules.                                                                                                               |
| `boundaries/route-literal`           | String literals, string literal types, and template literal heads that equal a configured route prefix or continue it after a `/`. `/apiary` and `api/v1` are accepted for the prefix `/api`.                                                                                                       |
| `boundaries/source-root`             | A file inside a configured package directory but outside that package's source folders, such as `connector/core/link.ts` when the only source folder is `src`. Reports once per file, on line 1.                                                                                                    |

Module specifiers come from static imports, re-exports, external `import = require(...)` declarations, bare `require(...)` calls, and dynamic `import(...)`. String literals and templates without substitutions count. Other strings and type-level `import('module')` queries do not. A shadowed `require` still counts because the source check uses syntax rather than name resolution.

These checks retain the source extractor's treatment of parentheses. For example, `require(('./value'))`, `(require)('./value')`, `(Reflect).get(value, key)`, and `(Reflect.get)(value, key)` are accepted.

## Options

Every rule accepts at most one options object. Unknown keys and invalid option types are errors. Boundary rules report findings without changing source.

| Option     | Rules                                | Meaning                                                                                                                                 |
| ---------- | ------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| `exempt`   | All                                  | Ordered path globs, default `[]`. A matching positive entry skips the file. A leading `!` re-includes it. The last matching entry wins. |
| `names`    | `reserved-internal-name`             | Required, non-empty list of reserved strings. Messages preserve each configured spelling.                                               |
| `rules`    | `reserved-specifier`                 | Required, non-empty list of specifier entries. Each entry has `name`, `match`, optional `except`, optional `allow`, and `message`.      |
| `segments` | `contracts-segment`                  | Required, non-empty ordered path globs that mark contracts-segment files. A leading `!` re-excludes a path.                             |
| `modules`  | `contracts-segment`                  | Module names a contracts segment may import, default `[]`.                                                                              |
| `tests`    | `contracts-segment`                  | Further module names that `*.test.ts` and `*.test.tsx` files in a segment may import, default `[]`.                                     |
| `prefixes` | `route-literal`                      | Required, non-empty list of route prefixes, such as `/api`. A prefix ending in `/` is an error.                                         |
| `message`  | `contracts-segment`, `route-literal` | Replaces the default finding message.                                                                                                   |
| `packages` | `source-root`                        | Required, non-empty ordered path globs that name package directories, such as `packages/*`.                                             |
| `roots`    | `source-root`                        | Required, non-empty list of top-level folder names that hold a package's code, such as `src` and `scripts`.                             |

Path globs match the whole repository-relative path, with forward slashes. `*` stays within a segment, `**` spans zero or more directories, and `?` and character classes match Unicode characters. Classes use Go’s `[^a]` negation; `[!a]` contains the literal characters `!` and `a`. A bare filename matches that root file; use `**/filename.ts` for any directory. Braces are literal. Blank and malformed patterns are errors.

`{package}` is rejected in `exempt` and `allow`. Expand it to each registered package directory before configuring fmtkit. There is no workspace registry in the linter.

Each specifier entry requires a unique, non-blank `name`, a non-empty `match` list, and a non-blank `message`. Built-in boundary rule names are reserved. `match` and `except` contain module names, not globs: `effect` matches `effect` and `effect/Layer`, but does not match `effection`. `allow` has the same ordered path semantics as `exempt`. An outer `exempt` skips every specifier entry for that file.

Configured findings use `boundaries/reserved-specifier/<name>` as their diagnostic code and preserve `message` verbatim. Severity and suppression use the configured `boundaries/reserved-specifier` rule. Standard token-backed comments such as `// eslint-disable-next-line boundaries/reserved-specifier` work; comment-like text in strings does not suppress findings.

In `modules` and `tests`, an entry is a module name with the same matching as `match`, except that an entry ending in `*` matches every module that starts with the text before the star: `node:*` matches `node:fs`, and `@framework-*` matches `@framework-go/codec`. A module also passes `contracts-segment` when one of its `/` segments, without a leading `#` or `@`, is `contracts`: `@living/contracts`, `#connector/core/contracts`, and `#contracts` all pass.

`source-root` judges a file by the longest package directory that contains it, so `connector/api/src/worker.ts` passes with the packages `connector` and `connector/api` and the root `src`. Files outside every package are not checked. Use `exempt` for configuration files at a package root, such as `**/vitest.config.ts`.

## Translate the mobile call and import restrictions

`boundaries/restricted-calls` is off by default. Its options contain a `rules` list of named entries and an optional outer `exempt` list. Each entry requires a unique, non-blank `name`, a non-empty `files` list, and a non-blank `message`. `files` and `exempt` use ordered repository-relative globs, with the last matching pattern winning. The outer `exempt` skips every entry for a file.

- `calls` matches bare and member call names. For a bare call through a named import, it also matches the original imported name. The binding determines whether a call uses that import.
- `members` matches calls with a static member name, including literal computed names. Both call lists accept name globs such as `use*Store`.
- `imports` matches extracted module specifiers. A plain name such as `@/services` matches itself and its subpaths. A glob such as `@/features/*/api/**` matches the whole specifier. Relative imports are normalised against the importing file and can also match patterns starting with `/` at the repository root. For example, `../composables/*` matches one level under the sibling directory, while `/src/features/*/composables/**` matches from any nesting depth.
- `except` uses the same patterns as `imports` and exempts matching dependencies from that entry.

Each matching entry reports `boundaries/restricted-calls/<name>` with the configured message verbatim. Severity and suppression use `boundaries/restricted-calls`.

The mobile example keeps React and data access hooks in composables, limits imports from feature presentation files and UI v2, and checks Hermes compatibility across all linted scripts.

```toml
"boundaries/restricted-calls" = ["error", { rules = [
	{
		name = "feature-hooks",
		files = ["src/features/*/components/**/*.tsx", "src/features/*/screens/**/*.tsx", "!**/*.test.tsx", "!**/*.stories.tsx"],
		calls = [
			"useState", "useReducer", "useEffect", "useLayoutEffect", "useMemo", "useCallback", "useContext", "useRef",
			"useQuery", "useQueries", "useMutation", "useInfiniteQuery", "useQueryClient", "useMutationState",
			"useIsFetching", "useIsMutating", "useSuspenseQuery", "useSuspenseQueries", "useSuspenseInfiniteQuery",
			"usePrefetchQuery", "usePrefetchInfiniteQuery", "useQueryErrorResetBoundary", "use*Store",
		],
		message = "Move state, effects and data access into a feature composable.",
	},
	{
		name = "component-imports",
		files = ["src/features/*/components/**/*.tsx", "!**/*.test.tsx", "!**/*.stories.tsx"],
		imports = [
			"/src/features/*/composables/**", "/src/features/*/domain/**", "/src/features/*/api/**", "/src/features/*/store/**", "/src/services/**",
			"@/features/*/composables/**", "@/features/*/domain/**", "@/features/*/api/**", "@/features/*/store/**", "@/services",
		],
		message = "Feature components receive state and actions through props.",
	},
	{
		name = "screen-imports",
		files = ["src/features/*/screens/**/*.tsx", "!**/*.test.tsx", "!**/*.stories.tsx"],
		imports = [
			"/src/features/*/domain/**", "/src/features/*/api/**", "/src/features/*/store/**", "/src/services/**",
			"@/features/*/domain/**", "@/features/*/api/**", "@/features/*/store/**", "@/services",
		],
		message = "Feature screens access domain logic, state and services through composables.",
	},
	{
		name = "ui-v2-imports",
		files = ["src/shared/ui-v2/**"],
		imports = ["@/features", "@/services", "@/stores", "/src/features/**", "/src/services/**", "/src/stores/**"],
		message = "UI v2 stays independent of features, services and stores.",
	},
	{
		name = "hermes-to-sorted",
		files = ["**"],
		members = ["toSorted"],
		message = "Hermes has no Array.prototype.toSorted, and Vitest on Node cannot catch it; use [...items].sort().",
	},
] }]
```

## Translate Collections configuration

This example translates Collections' `cloud/boundaries.yml`, including its twelve specifier entries. It expands `{package}` using that consumer's registered directories and appends its two nullable-union allowlist files to `exempt`. Keep the reasons beside those entries when maintaining your own configuration.

The `lint.ignore` list retains the source roots derived from `cloud/oc.yml`. fmtkit still formats files outside those roots; the list scopes linting only. Update the roots and expanded package directories when the workspace registry changes.

```toml
[lint]
bundled = false
ignore = [
	"**",
	"!apps/**",
	"!connector/**",
	"!database/**",
	"!handover/**",
	"!identity/**",
	"!living/**",
	"!packages/**",
	"!portfolio/**",
	"!post-handover/**",
	"!pre-handover/**",
	"!vitest.cloudflare.config.ts",
	"!vitest.config.ts",
	"!vitest.coverage.config.ts",
	"!vitest.migrate.config.ts",
	"!vitest.runtime-coverage.config.ts",
]

[lint.rules]
"boundaries/exported-class-count" = "error"
"boundaries/barrel-only" = "error"
"boundaries/relative-module" = "error"
"boundaries/reserved-internal-name" = ["error", { names = ["lifecycle"] }]
"boundaries/dynamic-property-access" = "error"
"boundaries/explicit-any" = "error"
"boundaries/runtime-typeof" = ["error", { exempt = ["packages/primitives/src/json/json-record.ts"] }]
"boundaries/zod-infer" = "error"
"boundaries/nullable-union" = ["error", { exempt = [
	"**/*.test.ts",
	"**/*.test.tsx",
	"**/*.spec.ts",
	"**/*.spec.tsx",
	"**/*-dto.ts",
	"**/*-dto.tsx",
	"packages/*/src/contracts/**",
	"connector/core/contracts/**",
	"connector/plugins/*/*/contracts/**",
	"!packages/workspace/src/contracts/**",
	"living/src/contracts/**",
	"portfolio/src/contracts/**",
	"pre-handover/src/contracts/**",
	"handover/src/contracts/**",
	"post-handover/src/contracts/**",
	"identity/src/contracts/**",
	"packages/testing-api/src/**",
	"apps/tests/**",
	"handover/tests/**",
	"identity/tests/**",
	"living/tests/**",
	"portfolio/tests/**",
	"post-handover/tests/**",
	"pre-handover/tests/**",
	"packages/cache/src/**/dto/**",
	"packages/workflow/src/**/dto/**",
	"packages/container/src/**/dto/**",
	"packages/providers/src/**/dto/**",
	"packages/http/src/**/dto/**",
	"packages/primitives/src/**/dto/**",
	"packages/cloudflare-access/src/**/dto/**",
	"packages/kernel/src/**/dto/**",
	"packages/env/src/**/dto/**",
	"database/src/**/dto/**",
	"packages/auth/src/**/dto/**",
	"packages/gate/src/**/dto/**",
	"packages/access/src/**/dto/**",
	"packages/flags/src/**/dto/**",
	"packages/assistant/src/**/dto/**",
	"packages/devices/src/**/dto/**",
	"packages/twilio/src/**/dto/**",
	"packages/notifications/src/**/dto/**",
	"living/src/**/dto/**",
	"portfolio/src/**/dto/**",
	"pre-handover/src/**/dto/**",
	"handover/src/**/dto/**",
	"post-handover/src/**/dto/**",
	"identity/src/**/dto/**",
	"packages/offerings/src/**/dto/**",
	"connector/src/**/dto/**",
	"packages/events/src/**/dto/**",
	"packages/observability/src/**/dto/**",
	"packages/testing/src/**/dto/**",
	"packages/testing-faker/src/**/dto/**",
	"packages/testing-api/src/**/dto/**",
	"apps/api/src/**/dto/**",
	"connector/api/src/**/dto/**",
	"packages/migrate/src/**/dto/**",
	"apps/tests/src/**/dto/**",
	"packages/workspace/src/**/dto/**",
	"connector/**/dto/**",
	"packages/primitives/src/nullable/**",
	# Owned by the server notifications work.
	"packages/notifications/src/read/service.ts",
	# The optional-secret reveal helper is part of the Redacted API surface.
	"packages/primitives/src/redacted.ts",
] }]
"boundaries/reserved-specifier" = ["error", { rules = [
	{ name = "framework-cache", match = ["@omniyat-collection/framework/cache"], allow = ["packages/cache/**"], message = "@omniyat-collection/framework/cache may be imported only by packages/cache" },
	{ name = "framework-container", match = ["@omniyat-collection/framework/container"], allow = ["packages/container/**"], message = "@omniyat-collection/framework/container may be imported only by packages/container" },
	{ name = "framework-httpx", match = ["@omniyat-collection/framework/httpx"], except = ["@omniyat-collection/framework/httpx/routing/navigator"], allow = ["packages/http/**"], message = "@omniyat-collection/framework/httpx may be imported only by packages/http" },
	{ name = "framework-money", match = ["@omniyat-collection/framework/support/money"], allow = ["packages/kernel/src/money/money.ts"], message = "@omniyat-collection/framework/support/money may be imported only by packages/kernel/src/money/money.ts" },
	{ name = "framework-navigator", match = ["@omniyat-collection/framework/httpx/routing/navigator"], allow = ["packages/kernel/**"], message = "@omniyat-collection/framework/httpx/routing/navigator may be imported only by packages/kernel" },
	{ name = "framework-phone", match = ["@omniyat-collection/framework/support/phone"], allow = ["packages/auth/src/client/phone/**", "packages/testing-faker/src/**"], message = "@omniyat-collection/framework/support/phone may be imported only by packages/auth/src/client/phone and packages/testing-faker" },
	{ name = "framework-workflow", match = ["@omniyat-collection/framework/workflow"], allow = ["packages/workflow/**"], message = "@omniyat-collection/framework/workflow may be imported only by packages/workflow" },
	{ name = "better-result", match = ["better-result"], allow = ["packages/primitives/src/result.ts"], message = "better-result may be imported only by packages/primitives/src/result.ts" },
	{ name = "effect", match = ["effect", "@effect"], allow = ["packages/primitives/src/effect/**"], message = "effect may be imported only under packages/primitives/src/effect/" },
	{ name = "ai-sdk", match = ["ai", "@ai-sdk"], allow = ["packages/assistant/**"], message = "the AI SDK may be imported only by packages/assistant/" },
	{ name = "twilio", match = ["@twilio", "@omniyat/twilio", "twilio"], allow = ["packages/twilio/**", "packages/providers/**", "**/*.test.ts", "**/*.test.tsx"], message = "Twilio implementations may be imported only by provider composition" },
	{ name = "twilio-persistence", match = ["@db", "@omniyat/database", "drizzle-orm"], allow = ["**", "!packages/twilio/**", "**/*.test.ts", "**/*.test.tsx"], message = "Twilio adapters must emit consumer-owned results instead of accessing persistence" },
] }]
```

An `oc` allowlist entry becomes a final `exempt` path for its built-in rule. For a specifier entry, append the path to that entry's `allow` list so other entries continue to run. fmtkit does not accept `allowlist` or `frozen` options.

## Translate the Collections domain rules

The `contracts-segment` and `route-literal` rules port Collections' `domain-boundaries.contracts-segment` and `domain-boundaries.route-literal` checks from `packages/workspace/src/boundaries/rules/`. `source-root` has no `oc` counterpart; it keeps each registered package's code under its source folders. Expand the brace lists of package directories: braces are literal in these globs.

```toml
"boundaries/contracts-segment" = ["error", {
	segments = [
		"packages/*/src/**/contracts/**",
		"identity/auth/src/**/contracts/**",
		"handover/src/**/contracts/**",
		"identity/src/**/contracts/**",
		"living/src/**/contracts/**",
		"portfolio/src/**/contracts/**",
		"post-handover/src/**/contracts/**",
		"pre-handover/src/**/contracts/**",
		"database/src/**/contracts/**",
		"connector/src/**/contracts/**",
		"connector/api/src/**/contracts/**",
		"apps/*/src/**/contracts/**",
		# Its contracts folder reads contracts; it declares no wire contract.
		"!packages/workspace/src/**",
	],
	modules = ["@kernel", "@omniyat/kernel", "@primitives", "@omniyat/primitives", "@omniyat-collection/*", "@framework-*", "zod"],
	tests = ["node:*", "vitest", "yaml", "@testing", "@omniyat/testing", "#fixtures", "#handover/fixtures", "#identity/fixtures", "#living/fixtures", "#portfolio/fixtures", "#post-handover/fixtures", "#pre-handover/fixtures"],
	message = "a contracts segment may import only sibling contracts, kernel, primitives, Framework and zod",
}]
"boundaries/route-literal" = ["error", {
	prefixes = ["/api"],
	message = "route path string literals are forbidden; reference a Router member",
	exempt = [
		"**/*.test.ts",
		"**/*.test.tsx",
		# The Router modules own the canonical paths.
		"packages/kernel/src/routes/**",
		"packages/providers/src/routes/**",
		"packages/*/src/contracts/routes/**",
		"packages/*/src/contracts/routes.ts",
		"identity/auth/src/contracts/routes/**",
		"identity/auth/src/contracts/routes.ts",
		"connector/src/core/contracts/routes/**",
		# Better Auth's manifest names an external namespace.
		"identity/auth/src/engine/routes/**",
		"packages/workspace/src/boundaries/**",
		# Mailpit's REST surface is not an Omniyat route.
		"apps/api/scripts/proof/**",
		"identity/auth/src/core/email/mailpit.ts",
		"packages/testing/src/fakes/mailpit-email-provider.ts",
		# Structural mounts and the auth wildcard.
		"apps/api/src/core/application.ts",
		"identity/auth/src/engine/auth-provider.ts",
	],
}]
"boundaries/source-root" = ["error", {
	packages = ["packages/*", "connector", "connector/api", "database", "handover", "identity", "identity/auth", "living", "portfolio", "post-handover", "pre-handover"],
	roots = ["src", "scripts", "tests", "fixtures", "seeds", "runtime-tests"],
	exempt = ["**/vitest.config.ts", "**/drizzle.config.ts"],
}]
```

On Collections `chore/config-hygiene` (4 November 2026), this configuration reports the same `contracts-segment` findings as the `oc` check with the connector included (nine, in five connector files), no `route-literal` findings, and no `source-root` findings.

## Scope and parser differences

The rules check authored `.ts` and `.tsx` files and skip `.d.ts`, matching the source extractor. fmtkit discovers files independently of the `oc` workspace registry; use `lint.ignore` or `files.exclude` to retain the same source roots. JavaScript files and embedded scripts in other file types do not run these rules.

Both implementations inspect syntax without TypeScript type checking. oxc preserves the valid syntax used by these checks, including directives, optional calls, escaped identifiers, and parenthesised types. No detection difference was found in the ported fixtures. Malformed TypeScript differs: the compiler API can recover an AST and emit boundary facts, while fmtkit reports a syntax error and does not run native rules over that file. fmtkit also uses its standard line, column, and diagnostic sorting rather than the extractor's pre-order finding order.

Two checks remain in `oc`: `registered-workspace` needs the workspace registry to establish file ownership, and `undeclared-workspace-dependency` needs that registry plus each package's `package.json`. The frozen-allowlist check also stays there because it compares configuration against a Git baseline. None belongs in a single-file syntax rule.

## Translate the mobile layer policy

`boundaries/layers` assigns each authored TypeScript file under `include` to a configured element and reports files without an element. `include` defaults to `["src/**"]`. It and `exempt` use the ordered path globs described above. The rule is off by default.

List `elements` in priority order. Each entry has a unique `name` and a directory `pattern` that covers that directory and all its descendants. The first matching element wins. In a pattern, `{feature}` captures one whole path segment, such as `living` in `src/features/living`. Put it before any `**` segment.

Each policy allows imports from its `from` element or elements to its `to` element or elements. The policies are checked in order and the first matching allowance applies. The default is `"disallow"`. A feature can import itself. Imports between different captured features require the target feature to appear in that policy's `features` list. A policy may also require a target `category` or restrict its `kind` to `"type-only"` or `"runtime"`. A mixed import, an empty import list, and a side-effect import count as runtime. A non-blank `message` can replace the generated messages.

Relative imports and configured alias prefixes resolve lexically from the importing file or the alias directory. Each alias key and directory ends in `/`. The longest matching prefix wins. Bare packages are skipped. An unclassified target under `include` is a finding. Categories are named file globs. For extensionless targets, they also test the target with `.ts` and `.tsx` appended.

The mobile translation below keeps `documents` and `visitBooking` available to other features. It also preserves the ESLint plugin's default allowances for imports within the same element.

```toml
"boundaries/layers" = ["error", {
	default = "disallow",
	aliases = { "@/" = "src/" },
	elements = [
		{ name = "app", pattern = "src/app" },
		{ name = "ui-v2", pattern = "src/shared/ui-v2" },
		{ name = "navigation", pattern = "src/navigation" },
		{ name = "provider", pattern = "src/providers" },
		{ name = "feature", pattern = "src/features/{feature}" },
		{ name = "shared-hook", pattern = "src/shared/hooks" },
		{ name = "shared-util", pattern = "src/shared/utils" },
		{ name = "service", pattern = "src/services" },
		{ name = "store", pattern = "src/stores" },
		{ name = "asset", pattern = "src/assets" },
		{ name = "i18n", pattern = "src/i18n" },
		{ name = "config", pattern = "src/config" },
	],
	categories = { route-config = "src/navigation/*/routes.ts", form-error-focus = "src/shared/utils/formErrorFocus.ts" },
	policies = [
		{ from = "ui-v2", to = "ui-v2" },
		{ from = "app", to = ["app", "feature", "navigation", "provider"] },
		{ from = "navigation", to = ["navigation", "config", "asset", "feature", "i18n", "provider", "service", "store", "ui-v2"] },
		{ from = ["navigation", "ui-v2"], to = "shared-util", category = "form-error-focus" },
		{ from = "provider", to = ["provider", "config", "i18n", "service", "store", "ui-v2"] },
		{ from = "feature", to = "navigation", category = "route-config" },
		{ from = "feature", to = "feature", features = ["documents", "visitBooking"] },
		{ from = "feature", to = ["config", "i18n", "service", "shared-hook", "asset", "shared-util", "store", "ui-v2"] },
		{ from = "shared-hook", to = ["shared-hook", "shared-util"] },
		{ from = "store", to = ["store", "config", "service"] },
		{ from = "service", to = ["service", "config"] },
		{ from = "shared-util", to = "shared-util" },
		{ from = "asset", to = "asset" },
		{ from = "i18n", to = "i18n" },
		{ from = "config", to = "config" },
	],
}]
```
