//! Native in-process Go analyzer and fast path.
//!
//! Runs lexing, parsing, `spacing`, `gofmt`-clean verification, `goimports`-clean
//! verification, `naming`, `go/*` lint, and complexity scoring in pure Rust on
//! Rayon workers using a reusable thread-local flat [`ast::Arena`].
//!
//! Any file that fails to parse, is not provably `gofmt`/`goimports`-clean,
//! requires `resolve_imports`, or needs non-trivial rewrites returns
//! [`NativeOutcome::Fallback`] so the caller hands it to `fmtkit-go-helper`.

mod ast;
mod complexity;
mod gofmt;
mod imports;
mod lexer;
mod lint;
mod naming;
mod parser;
mod spacing;

use std::cell::RefCell;

use fmtkit_core::Diagnostic;

use crate::{Reply, Steps};

/// Result of attempting to process a Go file natively in Rust.
pub enum NativeOutcome {
    /// Fully processed with output guaranteed identical to `fmtkit-go-helper`.
    Done(Reply),
    /// Hand off to `fmtkit-go-helper` for authoritative Go processing.
    Fallback,
}

struct ThreadBuffers {
    arena: ast::Arena,
    raw_buf: Vec<u8>,
    out_buf: Vec<u8>,
    tab: gofmt::TabScratch,
}

impl Default for ThreadBuffers {
    fn default() -> Self {
        Self { arena: ast::Arena::default(), raw_buf: Vec::with_capacity(16 << 10), out_buf: Vec::with_capacity(16 << 10), tab: gofmt::TabScratch::default() }
    }
}

thread_local! {
    static GO_NATIVE: RefCell<ThreadBuffers> = RefCell::new(ThreadBuffers::default());
}

/// Attempt to process Go source bytes natively in Rust.
///
/// Returns [`NativeOutcome::Done`] only when every enabled step produces a
/// 100% verified result identical to `fmtkit-go-helper`; otherwise returns
/// [`NativeOutcome::Fallback`].
pub fn try_process(rel: &str, src_bytes: &[u8], steps: Steps) -> NativeOutcome {
    if steps.resolve_imports {
        return NativeOutcome::Fallback;
    }

    let Ok(src) = std::str::from_utf8(src_bytes) else {
        return NativeOutcome::Fallback;
    };

    GO_NATIVE.with(|cell| {
        let mut bufs = cell.borrow_mut();
        let outcome = run_in_arena(rel, src, steps, &mut bufs);

        // Release unusually large retained buffers (> 4 MiB).
        if bufs.raw_buf.capacity() > (4 << 20) {
            bufs.raw_buf = Vec::with_capacity(16 << 10);
        }
        if bufs.out_buf.capacity() > (4 << 20) {
            bufs.out_buf = Vec::with_capacity(16 << 10);
        }

        outcome
    })
}

fn run_in_arena(rel: &str, src: &str, steps: Steps, bufs: &mut ThreadBuffers) -> NativeOutcome {
    bufs.arena.clear();

    let ast::Arena { tokens, comments, lines, .. } = &mut bufs.arena;

    if lexer::lex(src, tokens, comments, lines).is_err() {
        return NativeOutcome::Fallback;
    }

    let Ok(file) = parser::parse_file(&mut bufs.arena) else {
        return NativeOutcome::Fallback;
    };

    let mut reply = Reply::default();
    let mut pure_blank_lines = false;
    let mut preserves_gofmt = false;
    let mut gofmt_clean = false;
    let mut formatted_output: Option<Vec<u8>> = None;

    // 1. Spacing
    if steps.spacing {
        let Ok(res) = spacing::analyze(rel, src, &bufs.arena, &file, steps.check_mode) else {
            return NativeOutcome::Fallback;
        };

        reply.violations = res.violations;

        if res.changed {
            reply.changed = true;
            reply.applied.push("spacing".to_owned());
            pure_blank_lines = res.pure_blank_lines;
            preserves_gofmt = res.preserves_gofmt;
            gofmt_clean = res.gofmt_clean;
            formatted_output = res.formatted;
        }
    }

    // 2. Gofmt
    let mut gofmt_ran = false;

    if steps.gofmt {
        if gofmt_clean {
            gofmt_ran = true;
        } else if !reply.changed || preserves_gofmt {
            if !gofmt::is_gofmt_clean(src, &bufs.arena, &file, &mut bufs.raw_buf, &mut bufs.out_buf, &mut bufs.tab) {
                return NativeOutcome::Fallback;
            }

            gofmt_ran = true;
        } else {
            return NativeOutcome::Fallback;
        }
    }

    // 3. Goimports (FormatOnly: true, empty LocalPrefix)
    if steps.goimports {
        if !imports::imports_already_clean(src, &bufs.arena, &file) {
            return NativeOutcome::Fallback;
        }

        if !gofmt_ran && !gofmt::is_gofmt_clean(src, &bufs.arena, &file, &mut bufs.raw_buf, &mut bufs.out_buf, &mut bufs.tab) {
            return NativeOutcome::Fallback;
        }
    }

    // In format mode with spacing changes (pure blank lines), re-lex/parse the
    // modified output so naming/lint/complexity report exact final line numbers.
    let (check_src, check_file) = if !steps.check_mode
        && let Some(ref bytes) = formatted_output
    {
        let Ok(s) = std::str::from_utf8(bytes) else {
            return NativeOutcome::Fallback;
        };

        bufs.arena.clear();

        let ast::Arena { tokens, comments, lines, .. } = &mut bufs.arena;

        if lexer::lex(s, tokens, comments, lines).is_err() {
            return NativeOutcome::Fallback;
        }

        let Ok(f) = parser::parse_file(&mut bufs.arena) else {
            return NativeOutcome::Fallback;
        };

        (s, f)
    } else {
        (src, file)
    };

    // 4. Naming + go/* lint
    let naming_opts =
        naming::NamingOptions { max_words: steps.max_words as usize, max_local_words: steps.max_local_words as usize, package_stutter: steps.package_stutter };
    let mut lint_found = naming::check_file(rel, check_src, &bufs.arena, &check_file, naming_opts);
    let go_lint = lint::check_file(rel, check_src, &bufs.arena, &check_file, steps.lint);

    lint_found.extend(go_lint);

    // Mirror go/helper/format/format.go: if CheckMode + changed + !noShorten + onlyLineLength,
    // the formatted text might clear line-length violations -> fall back to helper for exact check.
    // Neither pure blank-line insertions nor declaration type-order moves can shorten any line.
    let cannot_shorten = (pure_blank_lines || preserves_gofmt) && reply.applied.len() == 1;

    if steps.check_mode && reply.changed && !cannot_shorten && only_line_length(&lint_found) {
        return NativeOutcome::Fallback;
    }

    reply.lint = lint_found;

    // 5. Complexity
    if steps.complexity {
        reply.complexity = complexity::score_file(rel, check_src, &bufs.arena, &check_file);
    }

    if !steps.check_mode {
        reply.output = formatted_output.unwrap_or_else(|| src.as_bytes().to_vec());
    }

    NativeOutcome::Done(reply)
}

fn only_line_length(found: &[Diagnostic]) -> bool {
    !found.is_empty() && found.iter().all(|d| d.rule == "go/line-length")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;

    fn full_steps(check_mode: bool) -> Steps {
        Steps {
            spacing: true,
            gofmt: true,
            goimports: true,
            resolve_imports: false,
            complexity: true,
            max_words: 4,
            max_local_words: 4,
            package_stutter: true,
            lint: Limits { max_depth: 4, max_nested_funcs: 3, max_line_length: 120, tab_width: 4 },
            check_mode,
            read_from_disk: false,
        }
    }

    #[test]
    fn handles_clean_rich_go_file_natively() {
        let src = r#"// Package widget provides helpers.
package widget

import (
	"fmt"
	"math/rand"
	"slices"
	"sort"

	"example.com/dep"
)

type Box[T any] struct {
	Value T      `json:"value"` // aligned field
	Label string `json:"label"`
}

type Runner interface {
	Run(ctx any) error
	fmt.Stringer
}

const (
	KindAlpha int = iota // alpha
	KindBeta             // beta
)

var (
	shortName = "ok"
	longerVar = 1 + 2*3
)

func (b *Box[T]) Show(items []int, ch chan<- int, rch <-chan int) (string, error) {
	var total int

	if len(items) > 0 && items[0] != 0 || total == 1 {
		for i := 0; i < len(items); i++ {
			total += items[i]
		}
	} else if total < 0 {
		total = -total
	} else {
		total = 0
	}

	for i, v := range items {
		total += i + v
	}

	for range items {
		total++
	}

	switch x := any(b.Value).(type) {
	case int, string:
		_ = fmt.Sprint(x)
	default:
		_ = dep.Name
	}

	switch total {
	case 0:
		ch <- 1
	default:
		select {
		case v := <-rch:
			total += v
		default:
		}
	}

	fn := func(a, b int) int { return a + b }
	_ = fn(1, 2)
	_ = items[1+0 : len(items)]
	_ = map[string]int{
		"a":  1,
		"bb": 2,
	}

	sort.Ints(items)

	slices.Sort(items)

	_ = rand.Intn(10)

	defer func() {
		_ = total
	}()

	go func() {}()

	return fmt.Sprintf("%d", total), nil
}
"#;
        let NativeOutcome::Done(reply) = try_process("widget.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native fast path on clean gofmt-formatted Go file");
        };

        assert!(!reply.changed);
        assert_eq!(reply.violations, []);
        assert_eq!(reply.complexity.len(), 1);
        assert_eq!(reply.complexity[0].name, "(*Box[T]).Show");
        assert!(reply.complexity[0].cyclomatic > 1);
        assert!(reply.complexity[0].cognitive > 1);
    }

    #[test]
    fn detects_spacing_violations_and_applies_pure_blank_lines_in_format_mode() {
        let src = "package demo\n\nfunc f(x int) int {\n\tif x > 0 {\n\t\treturn 1\n\t}\n\treturn 0\n}\n";
        let NativeOutcome::Done(check) = try_process("demo.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native check outcome");
        };

        assert!(check.changed);
        assert_eq!(check.applied, vec!["spacing"]);
        assert_eq!(check.violations.len(), 1);
        assert_eq!(check.violations[0].message, "missing blank line before return statement");

        let NativeOutcome::Done(fmt_rep) = try_process("demo.go", src.as_bytes(), full_steps(false)) else {
            panic!("expected native format outcome");
        };

        assert!(fmt_rep.changed);
        assert_eq!(String::from_utf8(fmt_rep.output).unwrap(), "package demo\n\nfunc f(x int) int {\n\tif x > 0 {\n\t\treturn 1\n\t}\n\n\treturn 0\n}\n");
    }

    #[test]
    fn gofmt_verifier_rejects_unformatted_inputs_soundly() {
        let dirty_cases = [
            "package demo\n\nfunc f() {x:=1}\n",
            "package demo\n\n\nfunc f() {}\n",
            "package demo\n\nfunc f() {\n  x := 1\n}\n",
            "package demo\n\nfunc f() {}",
            "package demo\n\nvar x = 0X10\n",
            "package demo\n\nimport (\n\t\"os\"\n\t\"fmt\"\n)\n",
            "package demo\n\ntype S struct {\n\tA int\n\tLonger string\n}\n",
            "package demo\n\nfunc f() int {\n\treturn 1+ 2\n}\n",
            "package demo\n\n// +build linux\n\nfunc f() {}\n",
            "//line foo.go:1\npackage demo\n",
            "\u{FEFF}package demo\n",
            "package demo\r\n",
        ];

        for src in dirty_cases {
            assert!(
                matches!(try_process("dirty.go", src.as_bytes(), full_steps(true)), NativeOutcome::Fallback),
                "dirty input must fall back to go helper: {src:?}"
            );
        }
    }

    #[test]
    fn reports_naming_lint_and_complexity_accurately() {
        let src = r#"package worker

import "fmt"

type WorkerConfig struct {
	veryLongStructFieldNameHere bool
}

func WorkerStart(veryLongLocalParameterName int) bool {
	if veryLongLocalParameterName > 0 {
		for range []int{1} {
			if veryLongLocalParameterName > 1 {
				if veryLongLocalParameterName > 2 {
					if veryLongLocalParameterName > 3 {
						_ = fmt.Sprintf("a very long line that definitely exceeds the one hundred and twenty character limit here: %d %d", veryLongLocalParameterName, veryLongLocalParameterName)
					}
				}
			}
		}
	}

	call(func() {
		call(func() {
			call(func() {
				call(func() {})
			})
		})
	})

	return WorkerStart(0)
}

func call(fn func()) {
	fn()
}
"#;
        let NativeOutcome::Done(reply) = try_process("worker.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome");
        };

        let rules: Vec<&str> = reply.lint.iter().map(|d| d.rule.as_str()).collect();

        assert!(rules.contains(&"naming/no-package-stutter"), "rules={rules:?}");
        assert!(rules.contains(&"naming/max-name-words"), "rules={rules:?}");
        assert!(rules.contains(&"go/max-depth"), "rules={rules:?}");
        assert!(rules.contains(&"go/max-nested-funcs"), "rules={rules:?}");
        assert!(rules.contains(&"go/line-length"), "rules={rules:?}");
        assert_eq!(reply.complexity.len(), 2);
        assert!(reply.complexity[0].cognitive > 10);
    }

    #[test]
    fn falls_back_on_resolve_imports_embeds_invalid_utf8_and_syntax_errors() {
        let mut steps = full_steps(true);

        steps.resolve_imports = true;
        assert!(matches!(try_process("a.go", b"package a\n", steps), NativeOutcome::Fallback));

        let steps = full_steps(true);

        assert!(matches!(try_process("a.go", &[0xff, 0xfe], steps), NativeOutcome::Fallback));
        assert!(matches!(try_process("a.go", b"package a\n\nfunc broken(\n", steps), NativeOutcome::Fallback));
        assert!(matches!(try_process("a.go", b"package a\n\n//go:embed foo.txt\nvar s string\n", steps), NativeOutcome::Fallback));
    }

    #[test]
    fn handles_line_length_exceptions_and_naming_idioms() {
        let src = r#"package api

import "example.com/a/very/long/import/path/that/exceeds/one/hundred/and/twenty/characters/easily/when/checked/by/fmtkit"

//go:generate echo this directive line is intentionally longer than one hundred and twenty columns so directive exemption runs

// See https://example.com/a/very/long/url/that/exceeds/one/hundred/and/twenty/characters/so/the/url/exemption/runs/cleanly
func NewHTTPServerURLs(isAlreadyReadyFlag bool) bool {
	longString := "this string literal is intentionally longer than one hundred and twenty columns so the unbreakable string exemption runs"
	_ = longString

	return isAlreadyReadyFlag
}
"#;
        let NativeOutcome::Done(reply) = try_process("api.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome");
        };

        assert!(!reply.lint.iter().any(|d| d.rule == "go/line-length"), "unexpected line-length: {:?}", reply.lint);
        assert!(!reply.lint.iter().any(|d| d.rule == "naming/max-name-words"), "unexpected max-name-words: {:?}", reply.lint);
    }

    #[test]
    fn handles_multiline_calls_chains_and_composite_splits() {
        let src = r#"package demo

func f(a int,
	b int) {
	items := []int{
		1, 2,
		3,
	}

	_ = fmt.Sprintf(
		"%d %d",
		a,
		b,
	)

	_ = obj.
		First(a).
		Second(b)

	for range items {
		break
	}
}
"#;
        let NativeOutcome::Done(reply) = try_process("demo.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome");
        };

        assert!(reply.changed);
        assert!(reply.violations.iter().any(|v| v.message.contains("composite literal")));
    }

    #[test]
    fn handles_type_order_violation_natively() {
        let src = "package demo\n\nfunc f() int {\n\treturn 1\n}\n\ntype Late struct{ X int }\n";
        let NativeOutcome::Done(reply) = try_process("demo.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome");
        };

        assert!(reply.changed);
        assert!(reply.violations.iter().any(|v| v.message.contains("beginning of the file")));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn covers_operators_literals_tabwriter_and_control_flow() {
        let src = r#"package demo

import (
	"fmt"
	_ "io"
	. "math"
	s "strings"

	"github.com/example/pkg"

	"appengine/urlfetch"
)

type (
	Alias = int
	Num   interface {
		~int | ~int64 | ~float64
		fmt.Stringer
		Compute(a, b int) (int, error)
	}
	Empty   struct{}
	Aligned struct {
		ID      int    `json:"id"` // id field
		LongKey string `json:"long_key"`
		Empty
	}
)

const (
	Alpha = iota // first
	BetaLong
	Gamma = 0x1a + 0o7 + 0b101 + 1_000
	Delta = 1.5e-2 + .5 + 2i
	Char  = '\n'
	HexC  = '\x41'
	UniC  = '\u0041'
	BigC  = '\U00000041'
	OctC  = '\101'
	Raw   = `raw "text"`
	Esc   = "a\tb\n"
)

var (
	ch1 chan int
	ch2 chan<- int
	ch3 <-chan int
	fn  func(a ...int) []int
)

/* Block comment above function. */
func Exhaustive[T Num](a, b int, p *int, xs []int, m map[string]int, ch chan int) (int, error) {
	a += 1
	a -= 1
	a *= 2
	a /= 2
	a %= 3
	a &= 7
	a |= 1
	a ^= 2
	a <<= 1
	a >>= 1
	a &^= 1
	a++
	a--

	_ = a*b + a/b
	_ = a / *p
	_ = a & ^b
	_ = a + +b
	_ = a - -b
	_ = xs[a+1 : b+2 : cap(xs)]
	_ = xs[:b]
	_ = xs[a:]
	_ = xs[:]
	_ = m[s.TrimSpace("x")]
	_ = ^a
	_ = !false
	_ = (a + b) * (a - b)
	_ = (a < b && a <= b) || (a > b && a >= b) || (a == b && a != b) || (a&^b == 0)
	_ = (a<<1 | b>>1) ^ (a % 2)
	_ = Sqrt(4)

	defer func() {
		ch <- a
	}()

	for i := 0; i < 3; i++ {
		if i == 1 {
			continue
		} else if i == 2 {
			break
		}
	}

	for ; a < 10; a++ {
		break
	}

	for a < 10 {
		break
	}

	for {
		break
	}

	for i, v := range xs {
		_ = i + v
	}

	for i := range xs {
		_ = i
	}

	switch x := a; x {
	case 1, 2:
		// comment in case
		fallthrough
	case 3:
		// empty case comment
	default:
		_ = x
	}

	var anyVal any = a

	switch v := anyVal.(type) {
	case int, int64:
		_ = v
	default:
		_ = anyVal.(int)
	}

	select {
	case v := <-ch:
		_ = v
	case ch <- a:
	default:
		_ = <-ch
	}

	_ = func(vals ...int) int {
		if len(vals) == 0 {
			return 0
		}

		return vals[0]
	}(xs...)

	return int(pkg.Value), nil
}
"#;
        let NativeOutcome::Done(reply) = try_process("demo.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome on rich Go constructs");
        };

        assert!(!reply.changed);
        assert_eq!(reply.violations, []);
        assert_eq!(reply.complexity.len(), 1);
    }

    #[test]
    fn covers_imports_checks_and_fallbacks() {
        let mut steps = full_steps(true);

        steps.spacing = false;
        steps.gofmt = false;

        // Clean single import, grouped sorted imports, CGo import
        let clean = "package demo\n\nimport \"fmt\"\n\nvar _ = fmt.Println\n";

        assert!(matches!(try_process("a.go", clean.as_bytes(), steps), NativeOutcome::Done(_)));

        let cgo = "package demo\n\nimport \"C\"\nimport \"fmt\"\n\nvar _ = fmt.Println\n";

        assert!(matches!(try_process("cgo.go", cgo.as_bytes(), steps), NativeOutcome::Done(_)));

        // Unsorted imports must fall back
        let unsorted = "package demo\n\nimport (\n\t\"strings\"\n\t\"fmt\"\n)\n";

        assert!(matches!(try_process("u.go", unsorted.as_bytes(), steps), NativeOutcome::Fallback));

        // Multiple non-CGo import decls must fall back
        let multi = "package demo\n\nimport \"fmt\"\nimport \"os\"\n";

        assert!(matches!(try_process("m.go", multi.as_bytes(), steps), NativeOutcome::Fallback));

        // Mixed import groups without a separating blank line must fall back
        let mixed_group = "package demo\n\nimport (\n\t\"fmt\"\n\t\"github.com/a/b\"\n)\n";

        assert!(matches!(try_process("g.go", mixed_group.as_bytes(), steps), NativeOutcome::Fallback));

        // Duplicate path with unsorted aliases or trailing blank line before `)` must fall back
        let dup_alias = "package demo\n\nimport (\n\tb \"fmt\"\n\ta \"fmt\"\n)\n";

        assert!(matches!(try_process("da.go", dup_alias.as_bytes(), steps), NativeOutcome::Fallback));

        let trailing_blank = "package demo\n\nimport (\n\t\"fmt\"\n\n)\n";

        assert!(matches!(try_process("tb.go", trailing_blank.as_bytes(), steps), NativeOutcome::Fallback));

        // CRLF, line directive, and hex float fall back safely; labeled loops run natively
        assert!(matches!(try_process("crlf.go", b"package p\r\n", full_steps(true)), NativeOutcome::Fallback));
        assert!(matches!(try_process("ldir.go", b"package p\n//line x.go:1\nvar x = 1\n", full_steps(true)), NativeOutcome::Fallback));
        assert!(matches!(try_process("hex.go", b"package p\n\nvar x = 0x1p2\n", full_steps(true)), NativeOutcome::Fallback));
        assert!(matches!(try_process("lbl.go", b"package p\n\nfunc f() {\nL:\n\tfor {\n\t\tbreak L\n\t}\n}\n", full_steps(true)), NativeOutcome::Done(_)));
    }

    #[test]
    fn covers_complexity_recursion_and_naming_contexts() {
        let src = r"package user

type UserService struct {
	VeryLongStructFieldNameHere int
}

type Runner interface {
	VeryLongInterfaceMethodNameHere() int
}

func (s *UserService) VeryLongMethodReceiverNameHere(x int) int {
	if x <= 0 || (x > 1 && x < 5) || x == 9 {
		return s.VeryLongMethodReceiverNameHere(x - 1)
	}

	return x
}

func WalkRecursive(n int) int {
	if n <= 0 {
		return 0
	}

	return WalkRecursive(n - 1)
}
";
        let NativeOutcome::Done(reply) = try_process("user.go", src.as_bytes(), full_steps(true)) else {
            panic!("expected native outcome");
        };

        assert_eq!(reply.complexity.len(), 2);
        assert!(reply.lint.iter().any(|d| d.rule == "naming/no-package-stutter"));
        assert!(reply.lint.iter().any(|d| d.rule == "naming/max-name-words" && d.message.contains("receiver type")));
        assert!(reply.lint.iter().any(|d| d.rule == "naming/max-name-words" && d.message.contains("struct")));
        assert!(reply.lint.iter().any(|d| d.rule == "naming/max-name-words" && d.message.contains("interface")));
    }

    #[test]
    fn falls_back_on_malformed_go_and_build_tags() {
        let cases = [
            "package p\n😀\n",
            "package p\nvar x = 0x\n",
            "package p\nvar s = \"\\q\"\n",
            "package p\nvar r = 'ab'\n",
            "package p\nvar x\n",
            "package p\nfunc f() { go g }\n",
            "package p\nfunc f() { defer g }\n",
            "//go:build linux\npackage p\n",
        ];

        for src in cases {
            assert!(matches!(try_process("bad.go", src.as_bytes(), full_steps(true)), NativeOutcome::Fallback), "expected fallback for: {src:?}");
        }

        // Clean canonical `//go:build` directives separated by a blank line stay native.
        for clean in [
            "// Copyright 2026\n\n//go:build linux && !cgo\n\npackage p\n\nvar x = 1\n",
            "//go:build linux || darwin\n\npackage p\n\nvar x = 1\n",
            "//go:build unix\n\npackage p\n\nvar x = 1\n",
        ] {
            assert!(matches!(try_process("ok.go", clean.as_bytes(), full_steps(true)), NativeOutcome::Done(_)), "expected native for: {clean:?}");
        }

        // Non-canonical `//go:build` directives fall back safely.
        for bad in [
            "//go:build  linux\n\npackage p\n",
            "//go:build a && b || c\n\npackage p\n",
            "//go:build linux\n//go:build darwin\n\npackage p\n",
            "/* license */\n//go:build linux\n\npackage p\n",
            "package p\n\n//go:build linux\n",
        ] {
            assert!(matches!(try_process("bad.go", bad.as_bytes(), full_steps(true)), NativeOutcome::Fallback), "expected fallback for: {bad:?}");
        }
    }
}
