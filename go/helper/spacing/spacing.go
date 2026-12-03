package spacing

import (
	"bytes"
	"go/ast"
	"go/format"
	"go/token"
)

// Violation reports a single spacing finding. Line is 1-based.
type Violation struct {
	Rule    string
	File    string
	Line    int
	Message string
}

// Rule enforces blank-line, literal-item, and type-order spacing rules.
type Rule struct{}

// Result holds the output of ApplyWithInfo together with the initial parse
// state so callers can reuse the AST without re-parsing.
type Result struct {
	Violations []Violation
	Formatted  []byte
	Fset       *token.FileSet
	File       *ast.File
	// Changed reports whether Formatted differs from src (even when Formatted
	// is lazily omitted by ApplyWithOptions in check mode).
	Changed bool
	// PureBlankLines is true when Formatted differs from src solely by
	// inserting blank lines that cannot alter gofmt comment alignment.
	PureBlankLines bool
	// PreservesGofmt is true when gofmt idempotency on src implies gofmt
	// idempotency on Formatted and imports are untouched.
	PreservesGofmt bool
	// GofmtClean is true when Formatted is guaranteed to be gofmt-formatted
	// (because spacing ended with format.Source) and imports are untouched.
	GofmtClean bool
	// Materialize builds Formatted lazily when ApplyWithOptions skipped eager
	// rewriting in check mode.
	Materialize func() ([]byte, error)
}

// New returns the built-in spacing rule.
func New() Rule {
	return Rule{}
}

// Name returns the rule identifier used in reports.
func (Rule) Name() string {
	return "spacing"
}

// Apply parses the source once into a shared fileContext, then runs the four
// spacing analyzers over it in a fixed order: the blank-line inserter, the
// literal-item splitter, the type-order rewriter, and the embed-directive
// repairer. Analysis collects every violation up front. The blank lines and
// literal splits are applied together, as edits to the original source; split
// literals are then run through gofmt, since a split leaves the new lines
// unindented. The rest of the rewrite phase only runs when at least one
// violation was reported, and preserves the current sequencing of type
// reordering, embed repair, and embed collapse.
func (r Rule) Apply(path string, src []byte) ([]Violation, []byte, error) {
	res, err := r.ApplyWithInfo(path, src)

	if err != nil {
		return nil, nil, err
	}

	return res.Violations, res.Formatted, nil
}

// ApplyWithInfo is Apply, returning the initial parsed FileSet and AST of src
// and whether the rewrite was purely comment-free blank-line insertions.
func (r Rule) ApplyWithInfo(path string, src []byte) (Result, error) {
	return r.ApplyWithOptions(path, src, false)
}

// ApplyWithOptions is ApplyWithInfo; when checkMode is true and the only
// rewrite is pure blank-line insertions, Formatted is left nil and can be
// materialized lazily via Result.Materialize if a later step needs it.
func (r Rule) ApplyWithOptions(path string, src []byte, checkMode bool) (Result, error) {
	ctx, err := newFileContext(path, src)

	if err != nil {
		return Result{}, err
	}

	inserter := newBlankLineInserter(ctx)
	literals := newLiteralItemSplitter(ctx)
	typeOrder := newTypeOrderRewriter(ctx)
	embeds := newEmbedDirectiveRepairer(ctx)

	gapViolations, litViolations := scanGapsAndLiterals(path, ctx, inserter, literals)
	typeViolations := typeOrder.analyze(path)
	embedViolations := embeds.analyze(path)
	violations := joinViolations(gapViolations, litViolations, typeViolations, embedViolations)

	nearInline := len(inserter.insertions) > 0 && insertionsNearInlineComments(ctx.src, inserter.insertions)
	pureCandidate := len(inserter.insertions) > 0 &&
		len(literals.edits) == 0 &&
		len(typeViolations) == 0 &&
		!ctx.hasEmbed &&
		!nearInline

	if checkMode {
		lazy, ok := lazyCheckResult(
			path,
			ctx,
			inserter,
			literals,
			typeOrder,
			violations,
			typeViolations,
			pureCandidate,
			nearInline,
		)

		if ok {
			return lazy, nil
		}
	}

	formatted, reordered, err := applySpacingRewrites(
		path,
		ctx,
		inserter,
		literals,
		typeOrder,
		embeds,
		len(violations) > 0,
		len(typeViolations) > 0,
	)

	if err != nil {
		return Result{}, err
	}

	pureBlankLines := pureCandidate && !reordered

	return Result{
		Violations:     violations,
		Formatted:      formatted,
		Fset:           ctx.fset,
		File:           ctx.file,
		Changed:        !bytes.Equal(formatted, ctx.src),
		PureBlankLines: pureBlankLines,
		PreservesGofmt: pureBlankLines,
	}, nil
}

func lazyCheckResult(
	path string,
	ctx *fileContext,
	inserter *blankLineInserter,
	literals *literalItemSplitter,
	typeOrder *typeOrderRewriter,
	violations []Violation,
	typeViolations []Violation,
	pureCandidate bool,
	nearInline bool,
) (Result, bool) {
	if pureCandidate {
		return Result{
			Violations:     violations,
			Fset:           ctx.fset,
			File:           ctx.file,
			Changed:        true,
			PureBlankLines: true,
			PreservesGofmt: true,
			Materialize: func() ([]byte, error) {
				return applyEdits(ctx.src, inserter.edits()), nil
			},
		}, true
	}

	if len(literals.edits) > 0 && len(typeViolations) == 0 && !ctx.hasEmbed {
		return Result{
			Violations: violations,
			Fset:       ctx.fset,
			File:       ctx.file,
			Changed:    true,
			GofmtClean: true,
			Materialize: func() ([]byte, error) {
				formatted := applyEdits(ctx.src, inserter.edits(), literals.edits)

				return format.Source(formatted)
			},
		}, true
	}

	typeOnly := len(typeViolations) > 0 &&
		len(literals.edits) == 0 &&
		!ctx.hasEmbed &&
		!nearInline &&
		!declsHaveAdjacentLines(ctx)

	if typeOnly {
		return Result{
			Violations:     violations,
			Fset:           ctx.fset,
			File:           ctx.file,
			Changed:        true,
			PreservesGofmt: true,
			Materialize: func() ([]byte, error) {
				formatted := ctx.src

				if len(inserter.insertions) > 0 {
					formatted = applyEdits(ctx.src, inserter.edits())
				}

				reordered, _, err := typeOrder.rewrite(path, formatted)

				return reordered, err
			},
		}, true
	}

	return Result{}, false
}

func scanGapsAndLiterals(
	path string,
	ctx *fileContext,
	inserter *blankLineInserter,
	literals *literalItemSplitter,
) ([]Violation, []Violation) {
	var gapViolations []Violation

	var litViolations []Violation

	ast.Inspect(ctx.file, func(node ast.Node) bool {
		switch typed := node.(type) {
		case *ast.BlockStmt:
			inserter.analyzeStmtList(path, typed.List, &gapViolations)
		case *ast.CaseClause:
			inserter.analyzeStmtList(path, typed.Body, &gapViolations)
		case *ast.CommClause:
			inserter.analyzeStmtList(path, typed.Body, &gapViolations)
		case *ast.CompositeLit:
			literals.visitLit(path, typed, &litViolations)
		}

		return true
	})

	inserter.analyzeDecls(path, &gapViolations)

	return gapViolations, litViolations
}

func joinViolations(groups ...[]Violation) []Violation {
	total := 0

	for _, group := range groups {
		total += len(group)
	}

	if total == 0 {
		return nil
	}

	out := make([]Violation, 0, total)

	for _, group := range groups {
		out = append(out, group...)
	}

	return out
}

func applySpacingRewrites(
	path string,
	ctx *fileContext,
	inserter *blankLineInserter,
	literals *literalItemSplitter,
	typeOrder *typeOrderRewriter,
	embeds *embedDirectiveRepairer,
	hasViolations bool,
	hasTypeViolations bool,
) ([]byte, bool, error) {
	formatted := ctx.src

	if len(inserter.insertions) > 0 || len(literals.edits) > 0 {
		formatted = applyEdits(ctx.src, inserter.edits(), literals.edits)
	}

	if len(literals.edits) > 0 {
		var err error

		formatted, err = format.Source(formatted)

		if err != nil {
			return nil, false, err
		}
	}

	if !hasViolations {
		return formatted, false, nil
	}

	reordered := false

	if hasTypeViolations || ctx.hasEmbed {
		var err error

		formatted, reordered, err = typeOrder.rewrite(path, formatted)

		if err != nil {
			return nil, false, err
		}
	}

	if ctx.hasEmbed {
		var err error

		formatted, err = embeds.repair(path, formatted)

		if err != nil {
			return nil, false, err
		}

		formatted = collapseEmbedSpacing(formatted)
	}

	return formatted, reordered, nil
}

// insertionsNearInlineComments reports whether any blank-line insertion sits
// between two lines that both carry inline trailing comments (the only case
// where adding a blank line can alter gofmt's tabwriter comment alignment).
func insertionsNearInlineComments(src []byte, insertions map[int]struct{}) bool {
	for offset := range insertions {
		if offset < 0 || offset > len(src) {
			return true
		}

		// Preceding line: from the newline before offset-1 up to offset.
		prevEnd := offset

		if prevEnd > 0 && src[prevEnd-1] == '\n' {
			prevEnd--
		}

		prevStart := bytes.LastIndexByte(src[:prevEnd], '\n') + 1

		if !hasInlineComment(src[prevStart:prevEnd]) {
			continue
		}

		// Following line: from offset up to the next newline.
		nextEnd := len(src)

		if nl := bytes.IndexByte(src[offset:], '\n'); nl >= 0 {
			nextEnd = offset + nl
		}

		if hasInlineComment(src[offset:nextEnd]) {
			return true
		}
	}

	return false
}

// hasInlineComment reports whether line has non-whitespace code before a
// comment marker ("//" or "/*"). Standalone full-line comments are never
// column-aligned with adjacent lines by gofmt's tabwriter.
func hasInlineComment(line []byte) bool {
	trimmed := bytes.TrimSpace(line)

	if len(trimmed) == 0 || bytes.HasPrefix(trimmed, []byte("//")) || bytes.HasPrefix(trimmed, []byte("/*")) {
		return false
	}

	return bytes.Contains(trimmed, []byte("//")) || bytes.Contains(trimmed, []byte("/*"))
}

// declsHaveAdjacentLines reports whether any two non-import top-level
// declarations sit on consecutive lines, where inserting a blank line between
// them can break gofmt's cross-declaration alignment.
func declsHaveAdjacentLines(ctx *fileContext) bool {
	decls := ctx.file.Decls
	importsEnd := leadingImportDeclsEnd(decls)

	for i := importsEnd + 1; i < len(decls); i++ {
		prevEnd := ctx.tokFile.Line(decls[i-1].End())
		curPos := decls[i].Pos()

		if doc := declDocComment(decls[i]); doc != nil && doc.Pos() < curPos {
			curPos = doc.Pos()
		}

		if ctx.tokFile.Line(curPos) <= prevEnd+1 {
			return true
		}
	}

	return false
}
