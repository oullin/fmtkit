package format_test

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"go.ollin.sh/fmtkit/go/helper/format"
	"go.ollin.sh/fmtkit/go/helper/proto"
)

var allSteps = proto.Steps{Spacing: true, Gofmt: true, Goimports: true, Complexity: true}

func process(src string, steps proto.Steps) proto.Reply {
	req := proto.Request{Rel: "pkg/sample.go", Abs: "/repo/pkg/sample.go", Source: []byte(src), Steps: steps}

	return format.Process(req)
}

func TestProcessRunsStepsInOrderAndNamesTheOnesThatChanged(t *testing.T) {
	reply := process("package sample\nfunc run( ) {\n\tdefer println(\"done\")\n\treturn\n}\n", allSteps)

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	if !slices.Equal(reply.Applied, []string{"spacing", "gofmt"}) {
		t.Fatalf("applied = %v", reply.Applied)
	}

	want := "package sample\n\nfunc run() {\n\tdefer println(\"done\")\n\n\treturn\n}\n"

	if string(reply.Output) != want {
		t.Fatalf("output:\n%s", reply.Output)
	}

	found := reply.Violations

	if len(found) != 1 || found[0].Rule != "spacing" || found[0].Line != 4 || found[0].Column != 0 {
		t.Fatalf("violations = %#v", found)
	}
}

func TestProcessLeavesFormattedSourceAlone(t *testing.T) {
	src := "package sample\n\nimport \"embed\"\n\n//go:embed foo.txt\nvar rootTemplateFS embed.FS\n\ntype runtime struct{}\n"
	reply := process(src, allSteps)

	if reply.Error != "" || len(reply.Applied) != 0 || len(reply.Violations) != 0 || string(reply.Output) != src {
		t.Fatalf("reply = %#v", reply)
	}
}

func TestProcessRepairsGoEmbedDirectivePlacement(t *testing.T) {
	for _, directive := range []string{"//go:embed foo.txt", "//go:embed\tfoo.txt"} {
		for _, src := range []string{
			"package sample\n\nimport \"embed\"\n\n" + directive + "\n\ntype runtime struct{}\n\nvar rootTemplateFS embed.FS\n",
			"package sample\n\n" + directive + "\n\nimport \"embed\"\n\ntype runtime struct{}\n\nvar rootTemplateFS embed.FS\n",
		} {
			reply := process(src, allSteps)
			want := "package sample\n\nimport \"embed\"\n\n" + directive + "\nvar rootTemplateFS embed.FS\n\ntype runtime struct{}\n"

			if reply.Error != "" || string(reply.Output) != want {
				t.Fatalf("reply for %q = %q, %s", src, reply.Output, reply.Error)
			}
		}
	}
}

func TestProcessSupportsGo127Syntax(t *testing.T) {
	src := "package sample\n\ntype holder struct{}\n\nfunc (holder) Echo[T any](value T) T {return value}\n\ntype embedded struct {value string}\ntype record struct {embedded}\n\nvar _ = record{value:\"hello\"}\n"
	reply := process(src, allSteps)

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	for _, syntax := range []string{"func (holder) Echo[T any](value T) T", `record{value: "hello"}`} {
		if !strings.Contains(string(reply.Output), syntax) {
			t.Fatalf("Go 1.27 syntax was not preserved: %s", reply.Output)
		}
	}

	again := process(string(reply.Output), allSteps)

	if len(again.Applied) != 0 || string(again.Output) != string(reply.Output) {
		t.Fatalf("output is not stable: %#v", again)
	}
}

func TestProcessReportsTheFailingStep(t *testing.T) {
	src := "package sample\nfunc run("

	cases := map[string]proto.Steps{
		"spacing: ":    {Spacing: true, Gofmt: true},
		"gofmt: ":      {Gofmt: true},
		"goimports: ":  {Goimports: true},
		"complexity: ": {Complexity: true},
	}

	for prefix, steps := range cases {
		reply := process(src, steps)

		if !strings.HasPrefix(reply.Error, prefix) {
			t.Fatalf("error = %q, want prefix %q", reply.Error, prefix)
		}

		if string(reply.Output) != src || reply.Complexity != nil {
			t.Fatalf("a failed reply must carry the original source and no scores: %#v", reply)
		}
	}
}

func TestProcessNamesSpacingParseErrorsByRelativePath(t *testing.T) {
	reply := process("package sample\nfunc run(", proto.Steps{Spacing: true})

	if !strings.HasPrefix(reply.Error, "spacing: pkg/sample.go:") {
		t.Fatalf("error = %q", reply.Error)
	}
}

func TestGoimportsIsFormatOnlyByDefault(t *testing.T) {
	src := "package sample\n\nimport (\n\t\"strings\"\n\t\"fmt\"\n)\n\nfunc run() { fmt.Println(strings.TrimSpace(os.Args[0])) }\n"
	reply := process(src, proto.Steps{Goimports: true})

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	got := string(reply.Output)

	if strings.Contains(got, "\"os\"") {
		t.Fatalf("format-only goimports added an import:\n%s", got)
	}

	if !strings.Contains(got, "import (\n\t\"fmt\"\n\t\"strings\"\n)") {
		t.Fatalf("format-only goimports did not sort the imports:\n%s", got)
	}

	if !slices.Equal(reply.Applied, []string{"goimports"}) {
		t.Fatalf("applied = %v", reply.Applied)
	}
}

func TestGoimportsResolvesImportsWhenAsked(t *testing.T) {
	abs := filepath.Join(t.TempDir(), "sample.go")
	src := "package sample\n\nfunc run(){fmt.Println(strings.TrimSpace(\" ok \"))}\n"
	reply := format.Process(proto.Request{
		Rel:    "sample.go",
		Abs:    abs,
		Source: []byte(src),
		Steps:  proto.Steps{Goimports: true, ResolveImports: true},
	})

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	got := string(reply.Output)

	for _, want := range []string{"\"fmt\"", "\"strings\"", "fmt.Println(strings.TrimSpace(\" ok \"))"} {
		if !strings.Contains(got, want) {
			t.Fatalf("expected %q in:\n%s", want, got)
		}
	}
}

func TestProcessScoresTheFinalText(t *testing.T) {
	src := "package sample\nfunc run(a int) int {\n\tif a > 0 {\n\t\treturn 1\n\t}\n\treturn 0\n}\n"
	reply := process(src, allSteps)

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	want := []proto.Score{{Key: "pkg/sample.go#run", Name: "run", Line: 3, Cyclomatic: 2, Cognitive: 1}}

	if !slices.Equal(reply.Complexity, want) {
		t.Fatalf("complexity = %#v, want %#v", reply.Complexity, want)
	}
}

func TestProcessWithNoStepsEchoesTheSource(t *testing.T) {
	reply := process("not go at all", proto.Steps{})

	if reply.Error != "" || string(reply.Output) != "not go at all" || reply.Applied != nil {
		t.Fatalf("reply = %#v", reply)
	}
}

// The naming checks judge the final text, so their lines match the file
// fmtkit writes, and report into Lint rather than Violations.
func TestProcessChecksNamesOnTheFinalText(t *testing.T) {
	steps := proto.Steps{Gofmt: true, MaxWords: 1, MaxLocalWords: 1, PackageStutter: true}
	reply := process("package sample\nfunc run( ) {}\n\n\n\nfunc SampleRunner() {}\n", steps)

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	// gofmt drops two of the blank lines, so the input's line 6 is line 5.
	want := []string{"naming/max-name-words 5", "naming/no-package-stutter 5"}

	var got []string

	for _, v := range reply.Lint {
		got = append(got, fmt.Sprintf("%s %d", v.Rule, v.Line))
	}

	if !slices.Equal(got, want) || len(reply.Violations) != 0 {
		t.Fatalf("lint = %#v, violations = %#v", reply.Lint, reply.Violations)
	}

	if off := process("package sample\n\nfunc SampleRunner() {}\n", proto.Steps{Gofmt: true}); off.Lint != nil {
		t.Fatalf("naming ran while off: %#v", off.Lint)
	}

	broken := process("package sample\nfunc {", proto.Steps{MaxWords: 2})

	if !strings.HasPrefix(broken.Error, "naming: ") || broken.Lint != nil {
		t.Fatalf("broken = %#v", broken)
	}
}

func TestProcessLintsTheFinalTextAndDropsFindingsOnFailure(t *testing.T) {
	limits := proto.Limits{MaxDepth: 1, MaxNestedFuncs: 3, MaxLineLength: 40, TabWidth: 4}
	src := "package sample\nfunc run(xs []int) {\n    for range xs {\n        if true { println(xs, xs, xs, xs, xs, xs) }\n    }\n}\n"
	reply := process(src, proto.Steps{Gofmt: true, Lint: limits})

	if reply.Error != "" {
		t.Fatalf("error: %s", reply.Error)
	}

	var got []string

	for _, f := range reply.Lint {
		got = append(got, fmt.Sprintf("%s %d:%d", f.Rule, f.Line, f.Column))
	}

	// gofmt splits the if onto its own lines, so only the formatted text's
	// positions are right; its tabs count 4 columns, not the input's 8 spaces.
	want := []string{"go/max-depth 5:3", "go/line-length 6:32"}

	if !slices.Equal(got, want) {
		t.Fatalf("lint = %v, want %v\n%s", got, want, reply.Output)
	}

	if off := process(src, proto.Steps{Gofmt: true}); off.Lint != nil {
		t.Fatalf("lint with every limit off = %v", off.Lint)
	}

	failed := process("package sample\nfunc (", proto.Steps{Lint: limits})

	if !strings.HasPrefix(failed.Error, "lint: ") || failed.Lint != nil {
		t.Fatalf("reply = %#v", failed)
	}
}

// The checks share one parse of the final text: a text that does not parse
// fails the first step that needs it, and sharing changes no score.
func TestProcessParsesTheFinalTextOnceForEveryCheck(t *testing.T) {
	limits := proto.Limits{MaxDepth: 4, MaxNestedFuncs: 3, MaxLineLength: 120, TabWidth: 4}
	every := proto.Steps{MaxWords: 2, Complexity: true, Lint: limits}

	if broken := process("package sample\nfunc (", every); !strings.HasPrefix(broken.Error, "naming: ") {
		t.Fatalf("error = %q", broken.Error)
	}

	src := "package sample\n\n// run loops.\nfunc run(xs []int) {\n\tfor range xs {\n\t\tif len(xs) > 1 {\n\t\t\treturn\n\t\t}\n\t}\n}\n"
	alone := process(src, proto.Steps{Complexity: true})
	shared := process(src, every)

	if alone.Error != "" || shared.Error != "" || !slices.Equal(alone.Complexity, shared.Complexity) {
		t.Fatalf("complexity alone = %+v, with the other checks = %+v (%q)",
			alone.Complexity, shared.Complexity, shared.Error)
	}
}

func TestProcessReadFromDiskHandlesNormalGeneratedLargeAndMissing(t *testing.T) {
	dir := t.TempDir()
	normal := filepath.Join(dir, "normal.go")

	if err := os.WriteFile(normal, []byte("package sample\n\nfunc run() {}\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	steps := allSteps
	steps.CheckMode = true
	steps.ReadFromDisk = true

	reply := format.Process(proto.Request{Rel: "normal.go", Abs: normal, Steps: steps})

	if reply.Error != "" || reply.Changed || reply.Generated || reply.Output != nil {
		t.Fatalf("normal reply = %#v", reply)
	}

	generatedCases := []string{
		"\xEF\xBB\xBF// Code generated by tool. DO NOT EDIT.\r\npackage sample\n",
		"#!/usr/bin/env go\n/* header\nblock */\n/* inline */\n// Code generated by tool. DO NOT EDIT.\npackage sample\n",
	}

	for i, content := range generatedCases {
		genPath := filepath.Join(dir, fmt.Sprintf("gen%d.go", i))

		if err := os.WriteFile(genPath, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}

		genReply := format.Process(proto.Request{Rel: "gen.go", Abs: genPath, Steps: steps})

		if genReply.Error != "" || !genReply.Generated {
			t.Fatalf("case %d: reply = %#v", i, genReply)
		}
	}

	notGen := filepath.Join(dir, "notgen.go")
	notGenSrc := "/* inline */ package sample\n// Code generated by tool. DO NOT EDIT.\n"

	if err := os.WriteFile(notGen, []byte(notGenSrc), 0o600); err != nil {
		t.Fatal(err)
	}

	if r := format.Process(proto.Request{Rel: "notgen.go", Abs: notGen, Steps: steps}); r.Generated {
		t.Fatalf("expected non-generated, got %#v", r)
	}

	large := filepath.Join(dir, "large.go")
	largeSrc := "package sample\n\nvar payload = `" + strings.Repeat("a", 70*1024) + "`\n"

	if err := os.WriteFile(large, []byte(largeSrc), 0o600); err != nil {
		t.Fatal(err)
	}

	if r := format.Process(proto.Request{Rel: "large.go", Abs: large, Steps: steps}); r.Error != "" || r.Changed {
		t.Fatalf("large reply = %#v", r)
	}

	missing := format.Process(proto.Request{Rel: "missing.go", Abs: filepath.Join(dir, "missing.go"), Steps: steps})

	if !strings.HasPrefix(missing.Error, "read: ") {
		t.Fatalf("missing reply = %#v", missing)
	}
}

func TestProcessCheckModeMatchesLineLengthAndOriginalPositions(t *testing.T) {
	limits := proto.Limits{MaxDepth: 1, MaxNestedFuncs: 3, MaxLineLength: 40, TabWidth: 4}
	steps := proto.Steps{Spacing: true, Gofmt: true, Goimports: true, Complexity: true, CheckMode: true, Lint: limits}

	// Only line-length on disk, cleared when gofmt splits the line.
	clearedSrc := "package sample\n\nfunc run(xs []int) {\n\tif len(xs) > 0 { println(xs, xs, xs, xs) }\n}\n"
	cleared := process(clearedSrc, steps)

	if cleared.Error != "" || !cleared.Changed || cleared.Output != nil || len(cleared.Lint) != 0 {
		t.Fatalf("cleared reply = %#v", cleared)
	}

	// Only line-length on disk, still over the limit after formatting.
	stillLongSrc := "package sample\n\nfunc run(xs []int) {\n\tif len(xs) > 0 { println(xs, xs, xs, xs, xs, xs, xs, xs, xs) }\n}\n"
	stillLong := process(stillLongSrc, steps)

	if stillLong.Error != "" || !stillLong.Changed ||
		len(stillLong.Lint) != 1 || stillLong.Lint[0].Rule != "go/line-length" {
		t.Fatalf("stillLong reply = %#v", stillLong)
	}

	// Nesting finding remains after formatting, so both disk findings stay.
	bothSrc := "package sample\nfunc run(xs []int) {\n\tfor range xs {\n\t\tif len(xs) > 0 { println(xs, xs, xs, xs) }\n\t}\n}\n"
	both := process(bothSrc, steps)

	if both.Error != "" || !both.Changed || len(both.Lint) != 2 {
		t.Fatalf("both reply = %#v", both)
	}
}

func TestProcessImportFastPathsHandleEdgeCases(t *testing.T) {
	cases := []struct {
		name string
		src  string
		want string
	}{
		{
			name: "sorted stdlib and third-party groups",
			src:  "package sample\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n\n\t\"example.com/a\"\n\t\"example.com/b\"\n)\n\nvar _ = fmt.Sprint\nvar _ = strings.TrimSpace\n",
			want: "",
		},
		{
			name: "mixed stdlib and third-party in one group",
			src:  "package sample\n\nimport (\n\t\"fmt\"\n\t\"example.com/a\"\n)\n",
			want: "goimports",
		},
		{
			name: "unsorted duplicate import names and comments",
			src:  "package sample\n\nimport (\n\tb \"fmt\" // second\n\ta \"fmt\" // first\n)\n",
			want: "gofmt",
		},
		{
			name: "duplicate import comments out of order",
			src:  "package sample\n\nimport (\n\ta \"fmt\" // z\n\ta \"fmt\" // a\n)\n",
			want: "gofmt",
		},
		{
			name: "trailing blank line before closing paren",
			src:  "package sample\n\nimport (\n\t\"fmt\"\n\n)\n",
			want: "gofmt",
		},
		{
			name: "cgo and standard import",
			src:  "package sample\n\nimport \"C\"\n\nimport (\n\t\"appengine/urlfetch\"\n)\n",
			want: "",
		},
		{
			name: "two non-cgo import blocks",
			src:  "package sample\n\nimport \"fmt\"\n\nimport \"strings\"\n",
			want: "goimports",
		},
	}

	steps := proto.Steps{Gofmt: true, Goimports: true}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			reply := process(tc.src, steps)

			if reply.Error != "" {
				t.Fatalf("error: %s", reply.Error)
			}

			if tc.want == "" && len(reply.Applied) != 0 {
				t.Fatalf("applied = %v, want none", reply.Applied)
			}

			if tc.want != "" && !slices.Contains(reply.Applied, tc.want) {
				t.Fatalf("applied = %v, want %q", reply.Applied, tc.want)
			}
		})
	}
}

func TestProcessWithScratchAndLazyCheckPaths(t *testing.T) {
	dir := t.TempDir()
	small := filepath.Join(dir, "small.go")
	large := filepath.Join(dir, "large.go")
	smallSrc := "package sample\n\nfunc run() {\n\tx := 1\n\tif x > 0 {\n\t\treturn\n\t}\n}\n"

	if err := os.WriteFile(small, []byte(smallSrc), 0o600); err != nil {
		t.Fatal(err)
	}

	largeSrc := "package sample\n\n// " + strings.Repeat("a", 70*1024) + "\nfunc big() {}\n"

	if err := os.WriteFile(large, []byte(largeSrc), 0o600); err != nil {
		t.Fatal(err)
	}

	var scratch []byte

	steps := allSteps
	steps.CheckMode = true
	steps.ReadFromDisk = true

	smallReply := format.ProcessWithScratch(proto.Request{Rel: "small.go", Abs: small, Steps: steps}, &scratch)

	if smallReply.Error != "" || !smallReply.Changed {
		t.Fatalf("small scratch reply = %#v", smallReply)
	}

	largeReply := format.ProcessWithScratch(proto.Request{Rel: "large.go", Abs: large, Steps: steps}, &scratch)

	if largeReply.Error != "" || largeReply.Changed {
		t.Fatalf("large scratch reply = %#v", largeReply)
	}

	checkSteps := allSteps
	checkSteps.CheckMode = true
	checkSteps.Lint = proto.Limits{MaxLineLength: 60, TabWidth: 4}

	litSrc := "package sample\n\nvar items = []string{\n\t\"alpha-one-two\", \"beta-three-four\", \"gamma-five-six\",\n\t\"delta\",\n}\n"

	if reply := process(litSrc, checkSteps); reply.Error != "" || !reply.Changed || len(reply.Lint) != 0 {
		t.Fatalf("literal check reply = %#v", reply)
	}

	typeSrc := "package sample\n\nfunc first() {}\n\ntype late struct{}\n"
	typeReply := process(typeSrc, checkSteps)

	if typeReply.Error != "" || !typeReply.Changed || !slices.Equal(typeReply.Applied, []string{"spacing"}) {
		t.Fatalf("type-order check reply = %#v", typeReply)
	}
}

// BenchmarkProcess runs every step over this package's own source, the
// workload the profile tasks in scripts/task.sh record.
func BenchmarkProcess(b *testing.B) {
	src, err := os.ReadFile("format.go")

	if err != nil {
		b.Fatal(err)
	}

	limits := proto.Limits{MaxDepth: 4, MaxNestedFuncs: 3, MaxLineLength: 120, TabWidth: 4}
	steps := allSteps
	steps.MaxWords = 2
	steps.Lint = limits
	req := proto.Request{Rel: "format/format.go", Abs: "/repo/format/format.go", Source: src, Steps: steps}

	for b.Loop() {
		if reply := format.Process(req); reply.Error != "" {
			b.Fatal(reply.Error)
		}
	}
}
