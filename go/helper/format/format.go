// Package format runs the Go formatting pipeline on one file held in memory:
// the spacing rule, gofmt, goimports, then the naming checks, the go/* nesting
// and line-length checks, and complexity scoring of the result.
package format

import (
	"bytes"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"unicode/utf8"

	"go.ollin.sh/fmtkit/go/helper/complexity"
	"go.ollin.sh/fmtkit/go/helper/lint"
	"go.ollin.sh/fmtkit/go/helper/naming"
	"go.ollin.sh/fmtkit/go/helper/proto"
	"go.ollin.sh/fmtkit/go/helper/spacing"
)

// tree parses a text once, the first time a check needs it, and hands the same
// result to every check after it. When an already-parsed AST is available it
// reuses it directly.
type tree struct {
	rel    string
	src    []byte
	mode   parser.Mode
	fset   *token.FileSet
	file   *ast.File
	err    error
	parsed bool
}

type pipelineState struct {
	req            proto.Request
	current        []byte
	materialize    func() ([]byte, error)
	spacingChanged bool
	reply          proto.Reply
	origFset       *token.FileSet
	origFile       *ast.File
	curFset        *token.FileSet
	curFile        *ast.File
	pureBlankLines bool
	preservesGofmt bool
	gofmtClean     bool
	gofmtRan       bool
}

// Process runs the steps req selects, in v1's order: spacing, gofmt,
// goimports, then the naming and go/* checks and complexity on the final
// text (or on the input text when CheckMode is set and formatting would change
// the file). A step that fails stops the pipeline; the reply then carries the
// error as "<step>: <cause>", the original source as its output, and whatever
// earlier steps reported.
func Process(req proto.Request) proto.Reply {
	return ProcessWithScratch(req, nil)
}

// ProcessWithScratch is Process, reusing scratch as the read buffer when
// ReadFromDisk is enabled. The returned reply may alias scratch until the next
// call with the same buffer.
func ProcessWithScratch(req proto.Request, scratch *[]byte) proto.Reply {
	if req.Steps.ReadFromDisk {
		reply, done := loadFromDisk(&req, scratch)

		if done {
			return reply
		}
	}

	st := pipelineState{req: req, current: req.Source}

	if step, err := st.runSpacing(); err != nil {
		return failed(st.reply, st.req, step, err)
	}

	if step, err := st.runGofmtStep(); err != nil {
		return failed(st.reply, st.req, step, err)
	}

	if step, err := st.runGoimportsStep(); err != nil {
		return failed(st.reply, st.req, step, err)
	}

	return st.finalize()
}

func loadFromDisk(req *proto.Request, scratch *[]byte) (proto.Reply, bool) {
	data, err := readFileInto(req.Abs, scratch)

	if err != nil {
		return proto.Reply{Error: fmt.Sprintf("read: %v", err)}, true
	}

	if isGeneratedBytes(data) && utf8.Valid(data) {
		return proto.Reply{Generated: true}, true
	}

	req.Source = data

	return proto.Reply{}, false
}

func (st *pipelineState) ensureCurrent() ([]byte, error) {
	if st.materialize != nil {
		data, err := st.materialize()

		if err != nil {
			return nil, err
		}

		st.current = data
		st.materialize = nil
	}

	return st.current, nil
}

func (st *pipelineState) runSpacing() (string, error) {
	if !st.req.Steps.Spacing {
		return "", nil
	}

	res, err := spacing.New().ApplyWithOptions(st.req.Rel, st.current, st.req.Steps.CheckMode)

	if err != nil {
		return "spacing", err
	}

	st.origFset, st.origFile = res.Fset, res.File

	if len(res.Violations) > 0 {
		st.reply.Violations = make([]proto.Violation, len(res.Violations))

		for i, v := range res.Violations {
			st.reply.Violations[i] = proto.Violation{
				Rule:    v.Rule,
				Line:    wireUint(v.Line),
				Message: v.Message,
			}
		}
	}

	if res.Changed {
		st.spacingChanged = true
		st.reply.Applied = append(st.reply.Applied, "spacing")
		st.pureBlankLines = res.PureBlankLines
		st.preservesGofmt = res.PreservesGofmt
		st.gofmtClean = res.GofmtClean

		if res.Materialize != nil {
			st.materialize = res.Materialize
		} else {
			st.current = res.Formatted
		}
	} else {
		st.curFset, st.curFile = res.Fset, res.File
	}

	return "", nil
}

func (st *pipelineState) runGofmtStep() (string, error) {
	if !st.req.Steps.Gofmt {
		return "", nil
	}

	if st.gofmtClean {
		st.gofmtRan = true

		return "", nil
	}

	// When spacing preserves gofmt idempotency, check gofmt on the already-parsed
	// original AST first to avoid materializing and re-parsing.
	if st.preservesGofmt && st.origFile != nil {
		origFmt, _, _, err := runGofmt(st.req.Source, st.origFset, st.origFile, st.req.Steps.CheckMode)

		if err == nil && bytes.Equal(origFmt, st.req.Source) {
			st.gofmtRan = true

			return "", nil
		}
	}

	current, err := st.ensureCurrent()

	if err != nil {
		return "spacing", err
	}

	preserve := st.req.Steps.CheckMode && st.curFile == st.origFile
	formatted, fset, file, err := runGofmt(current, st.curFset, st.curFile, preserve)

	if err != nil {
		return "gofmt", err
	}

	st.gofmtRan = true
	st.acceptFormatted("gofmt", formatted, fset, file)

	return "", nil
}

func (st *pipelineState) runGoimportsStep() (string, error) {
	if !st.req.Steps.Goimports {
		return "", nil
	}

	skip := !st.req.Steps.ResolveImports &&
		(st.preservesGofmt || st.gofmtClean) &&
		st.gofmtRan &&
		st.curFile == nil &&
		st.origFile != nil &&
		importsAlreadyClean(st.origFset, st.origFile)

	if skip {
		return "", nil
	}

	current, err := st.ensureCurrent()

	if err != nil {
		return "spacing", err
	}

	preserve := st.req.Steps.CheckMode && st.curFile == st.origFile
	formatted, fset, file, err := runGoimports(st.req, current, st.curFset, st.curFile, st.gofmtRan, preserve)

	if err != nil {
		return "goimports", err
	}

	st.acceptFormatted("goimports", formatted, fset, file)

	return "", nil
}

func (st *pipelineState) acceptFormatted(step string, formatted []byte, fset *token.FileSet, file *ast.File) {
	if !bytes.Equal(formatted, st.current) {
		st.current = formatted
		st.reply.Applied = append(st.reply.Applied, step)
		st.curFset, st.curFile = nil, nil

		return
	}

	if fset == nil {
		return
	}

	st.curFset, st.curFile = fset, file

	if st.origFile == nil && bytes.Equal(st.current, st.req.Source) {
		st.origFset, st.origFile = fset, file
	}
}

func (st *pipelineState) finalize() proto.Reply {
	changed := st.materialize != nil || !bytes.Equal(st.current, st.req.Source)
	st.reply.Changed = changed

	if st.req.Steps.CheckMode && changed {
		return st.finalizeCheckChanged()
	}

	current, err := st.ensureCurrent()

	if err != nil {
		return failed(st.reply, st.req, "spacing", err)
	}

	final := newTreeWithAST(st.req, current, st.curFset, st.curFile)

	if step, err := st.scoreAndLint(final, false); err != nil {
		return failed(st.reply, st.req, step, err)
	}

	if !st.req.Steps.CheckMode {
		st.reply.Output = current
	}

	return st.reply
}

func (st *pipelineState) finalizeCheckChanged() proto.Reply {
	origTree := newTreeWithAST(st.req, st.req.Source, st.origFset, st.origFile)

	if step, err := st.scoreAndLint(origTree, true); err != nil {
		return failed(st.reply, st.req, step, err)
	}

	return st.reply
}

func (st *pipelineState) scoreAndLint(target *tree, checkChanged bool) (string, error) {
	lintFound, step, err := checks(st.req, target)

	if err != nil {
		return step, err
	}

	onlyBlankLines := st.pureBlankLines && len(st.reply.Applied) == 1

	if checkChanged && !onlyBlankLines && onlyLineLength(lintFound) {
		cleared, err := st.formattedClearsLineLength()

		if err != nil {
			return "lint", err
		}

		if cleared {
			lintFound = nil
		}
	}

	st.reply.Lint = lintFound

	if !st.req.Steps.Complexity {
		return "", nil
	}

	fset, file, err := target.parse()

	if err != nil {
		return "complexity", err
	}

	st.reply.Complexity = scoreFile(st.req.Rel, fset, file)

	return "", nil
}

func (st *pipelineState) formattedClearsLineLength() (bool, error) {
	current, err := st.ensureCurrent()

	if err != nil {
		return false, err
	}

	limits := lint.Limits{
		MaxLineLength: int(st.req.Steps.Lint.MaxLineLength),
		TabWidth:      int(st.req.Steps.Lint.TabWidth),
	}

	if !lint.HasLongLine(current, limits.MaxLineLength, limits.TabWidth) {
		return true, nil
	}

	fmtTree := newTreeWithAST(st.req, current, st.curFset, st.curFile)
	ffset, ffile, err := fmtTree.parse()

	if err != nil {
		return false, err
	}

	return len(lint.CheckFile(ffset, ffile, current, limits)) == 0, nil
}

func onlyLineLength(found []proto.Violation) bool {
	if len(found) == 0 {
		return false
	}

	for _, item := range found {
		if item.Rule != "go/line-length" {
			return false
		}
	}

	return true
}

func scoreFile(rel string, fset *token.FileSet, file *ast.File) []proto.Score {
	scored := complexity.ScoreFile(rel, fset, file)

	if len(scored) == 0 {
		return nil
	}

	out := make([]proto.Score, len(scored))

	for i, fn := range scored {
		out[i] = proto.Score{
			Key:        fn.Key,
			Name:       fn.Name,
			Line:       wireUint(fn.Line),
			Cyclomatic: wireUint(fn.Cyclomatic),
			Cognitive:  wireUint(fn.Cognitive),
		}
	}

	return out
}

// newTreeWithAST prepares to parse src for the checks req turns on, reusing
// (fset, file) when already parsed with comments.
func newTreeWithAST(req proto.Request, src []byte, fset *token.FileSet, file *ast.File) *tree {
	mode := parser.SkipObjectResolution

	if req.Steps.Lint.MaxLineLength > 0 {
		mode = lint.Mode
	}

	if fset != nil && file != nil {
		return &tree{rel: req.Rel, src: src, mode: mode, fset: fset, file: file, parsed: true}
	}

	return &tree{rel: req.Rel, src: src, mode: mode}
}

func (t *tree) parse() (*token.FileSet, *ast.File, error) {
	if !t.parsed {
		t.fset = token.NewFileSet()
		t.file, t.err = parser.ParseFile(t.fset, t.rel, t.src, t.mode)
		t.parsed = true
	}

	return t.fset, t.file, t.err
}

// checks runs the naming checks, then the go/* checks, against the final
// text. On failure it also returns the name of the step that failed: the
// first one that needed the text parsed.
func checks(req proto.Request, final *tree) ([]proto.Violation, string, error) {
	named, err := names(req, final)

	if err != nil {
		return nil, "naming", err
	}

	checked, err := lintFindings(req, final)

	if err != nil {
		return nil, "lint", err
	}

	return append(named, checked...), "", nil
}

// names runs the naming checks req turns on against the final text.
func names(req proto.Request, final *tree) ([]proto.Violation, error) {
	options := naming.Options{
		MaxWords:       int(req.Steps.MaxWords),
		MaxLocalWords:  int(req.Steps.MaxLocalWords),
		PackageStutter: req.Steps.PackageStutter,
	}

	if !options.Enabled() {
		return nil, nil
	}

	fset, file, err := final.parse()

	if err != nil {
		return nil, err
	}

	found := naming.CheckFile(fset, file, options)

	if len(found) == 0 {
		return nil, nil
	}

	out := make([]proto.Violation, len(found))

	for i, f := range found {
		out[i] = proto.Violation{
			Rule:    f.Rule,
			Line:    wireUint(f.Line),
			Column:  wireUint(f.Column),
			Message: f.Message,
		}
	}

	return out, nil
}

// lintFindings runs the go/* nesting and line-length checks req's limits turn
// on against the final text.
func lintFindings(req proto.Request, final *tree) ([]proto.Violation, error) {
	limits := lint.Limits{
		MaxDepth:       int(req.Steps.Lint.MaxDepth),
		MaxNestedFuncs: int(req.Steps.Lint.MaxNestedFuncs),
		MaxLineLength:  int(req.Steps.Lint.MaxLineLength),
		TabWidth:       int(req.Steps.Lint.TabWidth),
	}

	if limits.Off() {
		return nil, nil
	}

	fset, file, err := final.parse()

	if err != nil {
		return nil, err
	}

	found := lint.CheckFile(fset, file, final.src, limits)

	if len(found) == 0 {
		return nil, nil
	}

	out := make([]proto.Violation, len(found))

	for i, f := range found {
		out[i] = proto.Violation{
			Rule:    f.Rule,
			Line:    wireUint(f.Line),
			Column:  wireUint(f.Column),
			Message: f.Message,
		}
	}

	return out, nil
}

func failed(reply proto.Reply, req proto.Request, step string, err error) proto.Reply {
	reply.Error = fmt.Sprintf("%s: %v", step, err)
	reply.Output = req.Source
	reply.Complexity = nil
	reply.Lint = nil

	return reply
}

// wireUint narrows a non-negative line number or score to the wire's u32.
func wireUint(n int) uint32 {
	if n < 0 {
		return 0
	}

	return uint32(min(n, int(^uint32(0))))
}

var (
	genPrefix = []byte("// Code generated ")
	genSuffix = []byte(" DO NOT EDIT.")
	genBOM    = []byte("\xEF\xBB\xBF")
	genSlash  = []byte("//")
	genHash   = []byte("#!")
	genOpen   = []byte("/*")
	genClose  = []byte("*/")
)

// isGeneratedBytes mirrors fmtkit_discover::is_generated without copying
// data into a string or scanning past the leading comment header.
func isGeneratedBytes(data []byte) bool {
	data = bytes.TrimPrefix(data, genBOM)
	inBlock := false
	lineNum := 0

	for len(data) > 0 {
		var line []byte

		line, data = splitLineBytes(data)

		if inBlock {
			inBlock = !bytes.Contains(line, genClose)
			lineNum++

			continue
		}

		if isGeneratedMarker(line) {
			return true
		}

		nextBlock, ok := advanceHeaderComment(bytes.TrimSpace(line), lineNum)

		if !ok {
			return false
		}

		inBlock = nextBlock
		lineNum++
	}

	return false
}

func splitLineBytes(data []byte) ([]byte, []byte) {
	var line []byte

	if nl := bytes.IndexByte(data, '\n'); nl >= 0 {
		line = data[:nl]
		data = data[nl+1:]
	} else {
		line = data
		data = nil
	}

	if len(line) > 0 && line[len(line)-1] == '\r' {
		line = line[:len(line)-1]
	}

	return line, data
}

func isGeneratedMarker(line []byte) bool {
	return len(line) >= len(genPrefix)+len(genSuffix) &&
		bytes.HasPrefix(line, genPrefix) &&
		bytes.HasSuffix(line, genSuffix)
}

func advanceHeaderComment(trimmed []byte, lineNum int) (bool, bool) {
	if len(trimmed) == 0 || bytes.HasPrefix(trimmed, genSlash) {
		return false, true
	}

	if lineNum == 0 && bytes.HasPrefix(trimmed, genHash) {
		return false, true
	}

	rest, ok := bytes.CutPrefix(trimmed, genOpen)

	if !ok {
		return false, false
	}

	if end := bytes.Index(rest, genClose); end >= 0 {
		return false, len(bytes.TrimSpace(rest[end+2:])) == 0
	}

	return true, true
}
