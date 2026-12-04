package spacing

import (
	"bytes"
	"cmp"
	"go/ast"
	"go/parser"
	"go/token"
	"slices"
)

type declBlock struct {
	decl         ast.Decl
	effectivePos token.Pos
	anchored     bool
}

type declRegion struct {
	start int
	end   int
}

// typeOrderRewriter enforces that type declarations precede the other top-level
// declarations in a file, reading the shared parse state through ctx.
type typeOrderRewriter struct {
	ctx *fileContext
}

// newTypeOrderRewriter returns a rewriter bound to the shared parse state.
func newTypeOrderRewriter(ctx *fileContext) *typeOrderRewriter {
	return &typeOrderRewriter{ctx: ctx}
}

// analyze reports every type declaration that appears after a non-type
// declaration, labelling the returned violations with filename.
func (r *typeOrderRewriter) analyze(filename string) []Violation {
	if !r.ctx.hasEmbed {
		return r.analyzePlain(filename)
	}

	return r.analyzeWithEmbeds(filename)
}

func (r *typeOrderRewriter) analyzePlain(filename string) []Violation {
	var violations []Violation

	seenNonType := false

	for _, decl := range r.ctx.file.Decls {
		if isImportDecl(decl) {
			continue
		}

		if isTypeDecl(decl) {
			if seenNonType {
				violations = append(violations, r.typeOrderViolation(filename, decl))
			}

			continue
		}

		seenNonType = true
	}

	return violations
}

func (r *typeOrderRewriter) analyzeWithEmbeds(filename string) []Violation {
	var violations []Violation

	seenNonType := false

	for _, block := range topLevelDeclBlocks(r.ctx.file) {
		if isImportDecl(block.decl) {
			continue
		}

		if block.anchored {
			seenNonType = false

			continue
		}

		if isTypeDecl(block.decl) {
			if seenNonType {
				violations = append(violations, r.typeOrderViolation(filename, block.decl))
			}

			continue
		}

		seenNonType = true
	}

	return violations
}

func (r *typeOrderRewriter) typeOrderViolation(filename string, decl ast.Decl) Violation {
	return Violation{
		Rule:    "spacing",
		File:    filename,
		Line:    r.ctx.tokFile.Line(decl.Pos()),
		Message: "type definitions must appear at the beginning of the file",
	}
}

// rewrite splices every type declaration to the front of the file, reusing
// ctx's AST when src is unchanged and contains no embed directives.
func (r *typeOrderRewriter) rewrite(filename string, src []byte) ([]byte, bool, error) {
	var (
		fset *token.FileSet
		file *ast.File
		err  error
	)

	if !r.ctx.hasEmbed && bytes.Equal(src, r.ctx.src) {
		fset, file = r.ctx.fset, r.ctx.file
	} else {
		fset = token.NewFileSet()
		file, err = parser.ParseFile(fset, filename, src, parseMode)

		if err != nil {
			return nil, false, err
		}

		if r.ctx.hasEmbed {
			attachEmbedDirectiveDocs(file)
		}
	}

	desired := desiredDeclOrder(file, r.ctx.hasEmbed)

	if slices.Equal(file.Decls, desired) {
		return src, false, nil
	}

	// go/printer places comments by their recorded source positions, so
	// reprinting a file whose declarations moved detaches every comment from
	// its declaration and hoists body comments to file scope. Splice the
	// original text instead: each declaration travels as the literal bytes it
	// was written as, doc comment and body comments included.
	importsEnd := leadingImportDeclsEnd(file.Decls)
	regions := declSourceRegions(file.Decls[importsEnd:], fset, src)

	var out bytes.Buffer

	out.Grow(len(src) + 64)
	out.Write(bytes.TrimRight(src[:regions[file.Decls[importsEnd]].start], " \t\n"))

	for _, decl := range desired[importsEnd:] {
		region := regions[decl]

		out.WriteString("\n\n")
		out.Write(bytes.TrimSpace(src[region.start:region.end]))
	}

	// Trailing comments and blank lines past the last declaration in source
	// order belong to the file, not to whichever declaration ended up last, so
	// pin them to the end rather than letting them travel with a hoisted type.
	lastInSource := file.Decls[len(file.Decls)-1]

	if trailing := bytes.TrimSpace(src[regions[lastInSource].end:]); len(trailing) > 0 {
		out.WriteString("\n\n")
		out.Write(trailing)
	}

	out.WriteByte('\n')

	return out.Bytes(), true, nil
}

// declSourceRegions partitions the source text after the leading imports into
// one contiguous region per declaration, cut at the first line of each
// declaration's doc comment. Every byte belongs to exactly one region, so
// free-floating comments and blank lines travel with the declaration they
// follow and nothing is lost in a reorder.
func declSourceRegions(decls []ast.Decl, fset *token.FileSet, src []byte) map[ast.Decl]declRegion {
	lineStarts := buildLineStarts(src)
	regions := make(map[ast.Decl]declRegion, len(decls))
	starts := make([]int, len(decls))
	tokFile := fset.File(decls[0].Pos())
	lineOf := func(pos token.Pos) int {
		if tokFile != nil {
			return tokFile.Line(pos)
		}

		return fset.Position(pos).Line
	}

	for i, decl := range decls {
		pos := decl.Pos()

		if doc := declDocComment(decl); doc != nil && doc.Pos() < pos {
			pos = doc.Pos()
		}

		start := lineStartOffset(lineStarts, lineOf(pos))

		// A doc comment group can never reach back past the previous
		// declaration; clamp defensively so no byte lands in two regions.
		if i > 0 {
			prevEnd := lineStartOffset(lineStarts, lineOf(decls[i-1].End())+1)

			start = max(start, prevEnd)
		}

		starts[i] = start
	}

	for i, decl := range decls {
		var end int

		if i+1 < len(decls) {
			end = starts[i+1]
		} else {
			// The last declaration ends at the line after its body, not at EOF:
			// trailing comments and blank lines beyond it are the file's, not the
			// declaration's, so they must not travel when this declaration moves.
			end = min(lineStartOffset(lineStarts, lineOf(decl.End())+1), len(src))
		}

		regions[decl] = declRegion{start: starts[i], end: end}
	}

	return regions
}

func declDocComment(decl ast.Decl) *ast.CommentGroup {
	switch typed := decl.(type) {
	case *ast.FuncDecl:
		return typed.Doc
	case *ast.GenDecl:
		return typed.Doc
	}

	return nil
}

func topLevelDeclBlocks(file *ast.File) []declBlock {
	matches := embedDirectiveMatches(file)
	blocks := make([]declBlock, 0, len(file.Decls))

	for _, decl := range file.Decls {
		block := declBlock{
			decl:         decl,
			effectivePos: decl.Pos(),
		}

		if group, ok := matches[decl]; ok && group.Pos() < block.effectivePos {
			block.effectivePos = group.Pos()
			block.anchored = true
		}

		blocks = append(blocks, block)
	}

	slices.SortStableFunc(blocks, func(a declBlock, b declBlock) int {
		return cmp.Compare(a.effectivePos, b.effectivePos)
	})

	return blocks
}

func desiredDeclOrder(file *ast.File, hasEmbed bool) []ast.Decl {
	importsEnd := leadingImportDeclsEnd(file.Decls)

	if !hasEmbed {
		return desiredPlainDeclOrder(file.Decls, importsEnd)
	}

	blocks := topLevelDeclBlocks(file)
	preservedImports := map[ast.Decl]struct{}{}

	reordered := make([]ast.Decl, 0, len(blocks))

	for _, decl := range file.Decls[:importsEnd] {
		reordered = append(reordered, decl)
		preservedImports[decl] = struct{}{}
	}

	segment := make([]declBlock, 0, len(blocks)-importsEnd)
	flush := func() {
		for _, block := range segment {
			if isTypeDecl(block.decl) {
				reordered = append(reordered, block.decl)
			}
		}

		for _, block := range segment {
			if !isTypeDecl(block.decl) {
				reordered = append(reordered, block.decl)
			}
		}

		segment = segment[:0]
	}

	for _, block := range blocks {
		if _, ok := preservedImports[block.decl]; ok {
			continue
		}

		if block.anchored {
			flush()
			reordered = append(reordered, block.decl)

			continue
		}

		segment = append(segment, block)
	}

	flush()

	return reordered
}

func desiredPlainDeclOrder(decls []ast.Decl, importsEnd int) []ast.Decl {
	reordered := make([]ast.Decl, 0, len(decls))
	reordered = append(reordered, decls[:importsEnd]...)

	for _, decl := range decls[importsEnd:] {
		if isTypeDecl(decl) {
			reordered = append(reordered, decl)
		}
	}

	for _, decl := range decls[importsEnd:] {
		if !isTypeDecl(decl) {
			reordered = append(reordered, decl)
		}
	}

	return reordered
}

func leadingImportDeclsEnd(decls []ast.Decl) int {
	importsEnd := 0

	for importsEnd < len(decls) && isImportDecl(decls[importsEnd]) {
		importsEnd++
	}

	return importsEnd
}

func hasOutOfOrderTypeDecls(file *ast.File) bool {
	seenNonType := false

	for _, block := range topLevelDeclBlocks(file) {
		if isImportDecl(block.decl) {
			continue
		}

		if block.anchored {
			seenNonType = false

			continue
		}

		if isTypeDecl(block.decl) {
			if seenNonType {
				return true
			}

			continue
		}

		seenNonType = true
	}

	return false
}
