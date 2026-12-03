//go:build !unix

package format

import "os"

func readFileInto(path string, _ *[]byte) ([]byte, error) {
	return os.ReadFile(path)
}
