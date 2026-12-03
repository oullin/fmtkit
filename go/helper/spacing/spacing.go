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
	// PureBlankLines is true when Formatted differs from src solely by
	// inserting blank lines at line starts that do not sit adjacent to any
	// comment (so gofmt idempotency on src implies gofmt idempotency on
	// Formatted, and imports are untouched).
	PureBlankLines bool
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

	pureBlankLines := len(inserter.insertions) > 0 &&
		len(literals.edits) == 0 &&
		!reordered &&
		!ctx.hasEmbed &&
		!insertionsNearComments(ctx.src, inserter.insertions)

	return Result{
		Violations:     violations,
		Formatted:      formatted,
		Fset:           ctx.fset,
		File:           ctx.file,
		PureBlankLines: pureBlankLines,
	}, nil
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

// insertionsNearComments reports whether any blank-line insertion offset has a
// comment marker ("//" or "/*") on its immediately preceding or following line.
// Inserting a blank line between two lines that both carry inline comments can
// change gofmt's tabwriter comment alignment, so such files take the full
// gofmt re-parse path.
func insertionsNearComments(src []byte, insertions map[int]struct{}) bool {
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

		if hasCommentMarker(src[prevStart:prevEnd]) {
			return true
		}

		// Following line: from offset up to the next newline.
		nextEnd := len(src)

		if nl := bytes.IndexByte(src[offset:], '\n'); nl >= 0 {
			nextEnd = offset + nl
		}

		if hasCommentMarker(src[offset:nextEnd]) {
			return true
		}
	}

	return false
}

func hasCommentMarker(line []byte) bool {
	return bytes.Contains(line, []byte("//")) || bytes.Contains(line, []byte("/*"))
}
