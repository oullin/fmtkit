//go:build !unix

package format

import "os"

func readFileFast(path string) ([]byte, error) {
	return os.ReadFile(path)
}
