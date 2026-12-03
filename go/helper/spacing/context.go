package spacing

import (
	"bytes"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
)

// importAliases maps the identifier a file uses to the standard-library import
// path it refers to, restricted to the packages whose selector calls the
// spacing rule brackets with blank lines.
type importAliases map[string]string

// fileContext holds the parse state a spacing pass shares: the file is parsed
// once and the derived token-file and import-alias tables are built alongside it
// so every analyzer reads the same view of the source.
type fileContext struct {
	fset     *token.FileSet
	tokFile  *token.File
	file     *ast.File
	src      []byte
	aliases  importAliases
	hasEmbed bool
}

// stdlibSpacingDefault returns the default identifier for a standard-library
// import path whose selector calls receive blank-line spacing.
func stdlibSpacingDefault(path string) (string, bool) {
	switch path {
	case "sort":
		return "sort", true
	case "slices":
		return "slices", true
	case "math/rand", "math/rand/v2":
		return "rand", true
	default:
		return "", false
	}
}

// parseMode is the parser mode spacing needs: comments without legacy object resolution.
const parseMode = parser.ParseComments | parser.SkipObjectResolution

// newFileContext parses src and precomputes the shared token-file and
// import-alias tables. It returns an error when the source cannot be parsed or
// the parsed file has no backing token file.
func newFileContext(filename string, src []byte) (*fileContext, error) {
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, filename, src, parseMode)

	if err != nil {
		return nil, err
	}

	tokFile := fset.File(file.Pos())

	if tokFile == nil {
		return nil, fmt.Errorf("missing token file for %s", filename)
	}

	return &fileContext{
		fset:     fset,
		tokFile:  tokFile,
		file:     file,
		src:      src,
		aliases:  buildImportAliases(file),
		hasEmbed: bytes.Contains(src, []byte("go:embed")),
	}, nil
}

// lineStartOffset returns the byte offset at which the given 1-based line begins,
// using the token file's line table directly.
func (c *fileContext) lineStartOffset(line int) int {
	if line < 1 {
		return 0
	}

	count := c.tokFile.LineCount()

	if line > count {
		return c.tokFile.Size()
	}

	return c.tokFile.Offset(c.tokFile.LineStart(line))
}
