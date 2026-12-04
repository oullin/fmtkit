package format

import (
	"bytes"
	"go/ast"
	goformat "go/format"
	"go/parser"
	"go/printer"
	"go/token"
	"strconv"
	"strings"
	"sync"

	"go.ollin.sh/fmtkit/go/helper/proto"
	"golang.org/x/tools/imports"
)

// printerNormalizeNumbers matches go/format's internal flag (1 << 30).
const printerNormalizeNumbers = 1 << 30

// gofmtConfig matches go/format.Source's printer configuration.
var gofmtConfig = printer.Config{
	Mode:     printer.UseSpaces | printer.TabIndent | printerNormalizeNumbers,
	Tabwidth: 8,
}

var printBufPool = sync.Pool{
	New: func() any {
		return new(bytes.Buffer)
	},
}

// formatOnly is goimports without import resolution: it groups, sorts and
// formats the import blocks that are already there and never reads the disk.
var formatOnly = imports.Options{FormatOnly: true, Comments: true, TabIndent: true, TabWidth: 8}

// resolving is goimports with full import resolution, as the goimports CLI
// runs it. It reads the file's package directory and the module cache.
var resolving = imports.Options{Comments: true, TabIndent: true, TabWidth: 8}

// runGofmt formats src in canonical gofmt style, reusing (fset, file) when
// available. preserveAST prevents mutating file with ast.SortImports.
func runGofmt(
	src []byte,
	fset *token.FileSet,
	file *ast.File,
	preserveAST bool,
) ([]byte, *token.FileSet, *ast.File, error) {
	if file == nil {
		fs := token.NewFileSet()
		parsed, err := parser.ParseFile(fs, "", src, parser.ParseComments|parser.SkipObjectResolution)

		if err != nil {
			// Fall back to goformat.Source for fragments and exact error formatting.
			formatted, ferr := goformat.Source(src)

			return formatted, nil, nil, ferr
		}

		fset, file = fs, parsed
		preserveAST = false
	}

	if importsNeedGofmtSort(fset, file) {
		if preserveAST {
			formatted, err := goformat.Source(src)

			return formatted, nil, nil, err
		}

		ast.SortImports(fset, file)
	}

	formatted, err := printFile(fset, file, src)

	if err != nil {
		return nil, nil, nil, err
	}

	return formatted, fset, file, nil
}

// runGoimports runs goimports, skipping imports.Process when ResolveImports is
// off and the file's imports are already cleanly grouped and sorted.
func runGoimports(
	req proto.Request,
	src []byte,
	fset *token.FileSet,
	file *ast.File,
	gofmtRan bool,
	preserveAST bool,
) ([]byte, *token.FileSet, *ast.File, error) {
	if req.Steps.ResolveImports {
		filename := req.Abs

		if filename == "" {
			filename = req.Rel
		}

		formatted, err := imports.Process(filename, src, &resolving)

		return formatted, nil, nil, err
	}

	if file == nil {
		fs := token.NewFileSet()
		parsed, err := parser.ParseFile(fs, "", src, parser.ParseComments|parser.SkipObjectResolution)

		if err != nil {
			formatted, ierr := imports.Process("", src, &formatOnly)

			return formatted, nil, nil, ierr
		}

		fset, file = fs, parsed
		preserveAST = false
	}

	if importsAlreadyClean(fset, file) {
		if gofmtRan {
			return src, fset, file, nil
		}

		return runGofmt(src, fset, file, preserveAST)
	}

	formatted, err := imports.Process("", src, &formatOnly)

	return formatted, nil, nil, err
}

func printFile(fset *token.FileSet, file *ast.File, src []byte) ([]byte, error) {
	buf := printBufPool.Get().(*bytes.Buffer)
	buf.Reset()

	if cap := len(src) + len(src)/8 + 64; buf.Cap() < cap {
		buf.Grow(cap)
	}

	err := gofmtConfig.Fprint(buf, fset, file)

	if err != nil {
		printBufPool.Put(buf)

		return nil, err
	}

	if bytes.Equal(buf.Bytes(), src) {
		printBufPool.Put(buf)

		return src, nil
	}

	out := bytes.Clone(buf.Bytes())
	printBufPool.Put(buf)

	return out, nil
}

// importsNeedGofmtSort reports whether ast.SortImports could modify file.
func importsNeedGofmtSort(fset *token.FileSet, file *ast.File) bool {
	tf := fset.File(file.Pos())

	if tf == nil {
		return true
	}

	for _, decl := range file.Decls {
		d, ok := decl.(*ast.GenDecl)

		if !ok || d.Tok != token.IMPORT {
			return false
		}

		if d.Lparen.IsValid() && len(d.Specs) > 1 && declNeedsGofmtSort(tf, d) {
			return true
		}
	}

	return false
}

func declNeedsGofmtSort(tf *token.File, d *ast.GenDecl) bool {
	for j := 1; j < len(d.Specs); j++ {
		prev := d.Specs[j-1].(*ast.ImportSpec)
		cur := d.Specs[j].(*ast.ImportSpec)

		if tf.Line(cur.Pos()) > 1+tf.Line(prev.End()) {
			continue
		}

		prevPath, prevErr := strconv.Unquote(prev.Path.Value)
		curPath, curErr := strconv.Unquote(cur.Path.Value)

		if prevErr != nil || curErr != nil || importPairOutOfOrder(prev, cur, prevPath, curPath) {
			return true
		}
	}

	return false
}

func importPairOutOfOrder(prev, cur *ast.ImportSpec, prevPath, curPath string) bool {
	if curPath != prevPath {
		return curPath < prevPath
	}

	prevName, curName := importSpecName(prev), importSpecName(cur)

	if curName != prevName {
		return curName < prevName
	}

	return prev.Comment == nil || importSpecComment(cur) < importSpecComment(prev)
}

// importsAlreadyClean reports whether x/tools/imports with FormatOnly:true and
// empty LocalPrefix would leave the import declarations untouched (meaning the
// entire pass is equivalent to plain gofmt).
func importsAlreadyClean(fset *token.FileSet, file *ast.File) bool {
	tf := fset.File(file.Pos())

	if tf == nil {
		return false
	}

	nonCImports := 0
	seenNonImport := false

	for _, decl := range file.Decls {
		d, ok := decl.(*ast.GenDecl)

		if !ok || d.Tok != token.IMPORT {
			seenNonImport = true

			continue
		}

		if seenNonImport || len(d.Specs) == 0 {
			return false
		}

		if !declHasCImport(d) {
			nonCImports++

			if nonCImports > 1 {
				return false
			}
		}

		if d.Lparen.IsValid() && (!importBlockClean(tf, d) || hasInBlockNonTrailingComment(file, d)) {
			return false
		}
	}

	return true
}

func hasInBlockNonTrailingComment(file *ast.File, d *ast.GenDecl) bool {
	for _, cg := range file.Comments {
		if cg.End() <= d.Lparen || cg.Pos() >= d.Rparen {
			continue
		}

		trailing := false

		for _, spec := range d.Specs {
			if s, ok := spec.(*ast.ImportSpec); ok && s.Comment == cg {
				trailing = true

				break
			}
		}

		if !trailing {
			return true
		}
	}

	return false
}

func importBlockClean(tf *token.File, d *ast.GenDecl) bool {
	lastSpec := d.Specs[len(d.Specs)-1]
	lastLine := tf.PositionFor(lastSpec.Pos(), false).Line

	if rParenLine := tf.PositionFor(d.Rparen, false).Line; rParenLine > lastLine+1 {
		return false
	}

	var prev *ast.ImportSpec

	prevGroup := -1
	prevPath := ""

	for i, spec := range d.Specs {
		cur := spec.(*ast.ImportSpec)
		curPath, err := strconv.Unquote(cur.Path.Value)

		if err != nil {
			return false
		}

		curGroup := importGroupOf(curPath)
		separated := i > 0 && tf.Line(cur.Pos()) > 1+tf.Line(prev.End())

		if !separated && prev != nil && (curGroup != prevGroup || importPairOutOfOrder(prev, cur, prevPath, curPath)) {
			return false
		}

		prev = cur
		prevGroup = curGroup
		prevPath = curPath
	}

	return true
}

func declHasCImport(d *ast.GenDecl) bool {
	for _, spec := range d.Specs {
		if s, ok := spec.(*ast.ImportSpec); ok && s.Path.Value == `"C"` {
			return true
		}
	}

	return false
}

func importGroupOf(path string) int {
	if strings.HasPrefix(path, "appengine") {
		return 2
	}

	first := path

	if slash := strings.IndexByte(path, '/'); slash >= 0 {
		first = path[:slash]
	}

	if strings.ContainsRune(first, '.') {
		return 1
	}

	return 0
}

func importSpecName(s *ast.ImportSpec) string {
	if s.Name == nil {
		return ""
	}

	return s.Name.Name
}

func importSpecComment(s *ast.ImportSpec) string {
	if s.Comment == nil {
		return ""
	}

	return s.Comment.Text()
}
