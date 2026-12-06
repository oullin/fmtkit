# React Native rules

These native rules port checks from [`eslint-plugin-react-native`](https://github.com/Intellicode/eslint-plugin-react-native). They are off in the bundled policy. Enable the ones you want in `fmtkit.toml`:

```toml
[lint.rules]
"react-native/no-color-literals" = ["error", { allow = ["transparent"], exempt = ["src/theme/**"] }]
```

Each rule reads one file at a time and checks no types, so it matches what is written in the file.

## Colour literals

`react-native/no-color-literals` reports a colour written as a literal in a style, where a theme colour belongs:

```tsx
const styles = StyleSheet.create({
	card: { backgroundColor: '#FFFFFF' }, // reported
	title: { color: colours.text }, // fine
});

<View style={[styles.card, active && { borderColor: 'red' }]} />; // 'red' is reported
```

It reads the places `eslint-plugin-react-native` reads:

- each style in a `StyleSheet.create({...})` call;
- the value of every JSX attribute whose name contains `style` in any case, such as `style` and `contentContainerStyle`.

It also reads object literals typed as a React Native style. That covers a variable annotated `ViewStyle`, `TextStyle`, `ImageStyle` or `StyleProp<...>`, bare or qualified as `RN.ViewStyle`, and an object written `as` or `satisfies` one of them. A style value is followed through arrays, `?:`, `&&`, `||` and `??`.

In each style object, a property whose name contains `color` in any case (`color`, `backgroundColor`, `shadowColor`, `tintColor`) is reported when its value spells a colour. A value counts when it is a string or a template without substitutions, or either branch of a `?:` or logical expression is one. A colour is:

- a hex colour of 3, 4, 6 or 8 digits (`#fff`, `#00000080`);
- `rgb()`, `rgba()`, `hsl()` or `hsla()`;
- one of the 148 CSS named colours, or `transparent`, in any case.

Each literal is reported once, where it is written.

### Options

| Option                  | Default          | Meaning                                                                                                                                                  |
| ----------------------- | ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `allow`                 | `[]`             | Colour values kept on purpose, compared without case or whitespace: `"#FFF"` allows `'#fff'`, and `"rgba(0,0,0,0.5)"` allows `'rgba(0, 0, 0, 0.5)'`.     |
| `exempt`                | `[]`             | Ordered repository-relative globs of files the rule skips. A single `*` does not cross a `/`, a leading `!` re-includes a path, and the last match wins. |
| `styleSheetObjectNames` | `["StyleSheet"]` | The names `create` is called through, as ESLint's `react-native/style-sheet-object-names` setting lists them.                                            |

### Differences from ESLint

- ESLint reports the whole style object once and names every literal in it; fmtkit reports each colour literal.
- ESLint reports any literal under a colour key, such as `'inherit'`, `null` or `0`; fmtkit reports only strings that spell a colour, so numbers and keywords are left to TypeScript.
- ESLint matches only unquoted keys; fmtkit also matches quoted ones, such as `'tintColor'`.
- ESLint has no `allow`, `exempt` or typed-style support; it is configured through settings and file overrides.

Both leave alone computed keys, spreads, nested objects inside a style, templates with substitutions, and values a style reads from a variable or a function call, such as `colours.text` or `PlatformColor('label')`.
