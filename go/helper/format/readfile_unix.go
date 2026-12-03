//go:build unix

package format

import (
	"errors"
	"io"
	"os"
	"sync"
	"syscall"
)

const (
	readBufSize    = 64 * 1024
	maxScratchSize = 512 * 1024
)

var (
	// Limit concurrent open/read/close syscalls to avoid APFS/VFS lock
	// contention when many worker goroutines read thousands of files.
	readSem = make(chan struct{}, 4)

	readBufPool = sync.Pool{
		New: func() any {
			buf := make([]byte, readBufSize)

			return &buf
		},
	}
)

// readFileInto reads path without an extra fstat syscall or second EOF read for
// files smaller than the buffer. When scratch is non-nil, its backing array is
// reused directly so small files allocate zero bytes on the heap.
func readFileInto(path string, scratch *[]byte) ([]byte, error) {
	readSem <- struct{}{}

	defer func() { <-readSem }()

	fd, err := openReadOnly(path)

	if err != nil {
		return nil, err
	}

	var (
		bufPtr *[]byte
		buf    []byte
	)

	if scratch != nil {
		if cap(*scratch) < readBufSize {
			*scratch = make([]byte, readBufSize)
		}

		buf = (*scratch)[:cap(*scratch)]
	} else {
		bufPtr = readBufPool.Get().(*[]byte)
		buf = *bufPtr
	}

	n, err := readOnce(fd, buf)

	if err != nil {
		if bufPtr != nil {
			readBufPool.Put(bufPtr)
		}

		_ = syscall.Close(fd)

		return nil, err
	}

	if n < len(buf) {
		_ = syscall.Close(fd)

		if scratch != nil {
			return buf[:n], nil
		}

		out := make([]byte, n)
		copy(out, buf[:n])
		readBufPool.Put(bufPtr)

		return out, nil
	}

	// File is at least len(buf) bytes: hand the fd to os.NewFile and read the
	// remainder.
	file := os.NewFile(uintptr(fd), path)

	defer func() { _ = file.Close() }()

	rest, err := io.ReadAll(file)

	if err != nil {
		if bufPtr != nil {
			readBufPool.Put(bufPtr)
		}

		return nil, err
	}

	out := make([]byte, n+len(rest))
	copy(out, buf[:n])
	copy(out[n:], rest)

	if bufPtr != nil {
		readBufPool.Put(bufPtr)
	} else if len(out) <= maxScratchSize {
		*scratch = out
	}

	return out, nil
}

func openReadOnly(path string) (int, error) {
	for {
		fd, err := syscall.Open(path, syscall.O_RDONLY|syscall.O_CLOEXEC, 0)

		if !errors.Is(err, syscall.EINTR) {
			return fd, err
		}
	}
}

func readOnce(fd int, buf []byte) (int, error) {
	for {
		n, err := syscall.Read(fd, buf)

		if !errors.Is(err, syscall.EINTR) {
			return n, err
		}
	}
}
