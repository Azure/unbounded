// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

//go:build linux

package registryauth

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"strings"

	"golang.org/x/sys/unix"
)

// openIn opens rel below the directory dirfd with openat2, resolving every
// symbolic link as if dirfd were the filesystem root, so none leads outside
// it. A strict path refuses symbolic links altogether.
func (p nodePath) openIn(dirfd int, rel string, flags int, mode uint32) (int, error) {
	if rel == "" {
		rel = "."
	}

	resolve := uint64(unix.RESOLVE_IN_ROOT | unix.RESOLVE_NO_MAGICLINKS)
	if p.strict {
		resolve |= unix.RESOLVE_NO_SYMLINKS
	}

	for {
		fd, err := unix.Openat2(dirfd, rel, &unix.OpenHow{Flags: uint64(flags | unix.O_CLOEXEC), Mode: uint64(mode), Resolve: resolve})
		if errors.Is(err, unix.EINTR) || errors.Is(err, unix.EAGAIN) {
			continue
		}

		return fd, err
	}
}

// pathError describes a failed operation on p. A link refused on a strict path
// says so.
func (p nodePath) pathError(op string, err error) error {
	if p.strict && errors.Is(err, unix.ELOOP) {
		return fmt.Errorf("refusing symlink in registry-auth path %s: %w", p.inNode, err)
	}

	return &os.PathError{Op: op, Path: p.inNode, Err: err}
}

// withBase runs fn with a descriptor of the confinement directory.
func (p nodePath) withBase(fn func(basefd int) error) error {
	basefd, err := unix.Open(p.base, unix.O_PATH|unix.O_DIRECTORY|unix.O_CLOEXEC, 0)
	if err != nil {
		return &os.PathError{Op: "open", Path: p.base, Err: err}
	}
	defer unix.Close(basefd) //nolint:errcheck // read-only descriptor

	return fn(basefd)
}

func (p nodePath) open(flags int) (*os.File, error) {
	var file *os.File

	err := p.withBase(func(basefd int) error {
		fd, err := p.openIn(basefd, p.rel, flags, 0)
		if err != nil {
			return p.pathError("open", err)
		}

		file = os.NewFile(uintptr(fd), p.hostPath())

		return nil
	})

	return file, err
}

// readNodeFile reads the file at p.
func readNodeFile(p nodePath) ([]byte, error) {
	f, err := p.open(unix.O_RDONLY)
	if err != nil {
		return nil, err
	}
	defer f.Close() //nolint:errcheck // read-only file

	return io.ReadAll(f)
}

// openNodeFile opens the file at p for reading.
func openNodeFile(p nodePath) (*os.File, error) {
	return p.open(unix.O_RDONLY)
}

// readNodeDir lists the directory at p.
func readNodeDir(p nodePath) ([]os.DirEntry, error) {
	f, err := p.open(unix.O_RDONLY | unix.O_DIRECTORY)
	if err != nil {
		return nil, err
	}
	defer f.Close() //nolint:errcheck // read-only directory

	return f.ReadDir(-1)
}

// writeNodeFile atomically writes content to p, creating its parent
// directories, and reports whether the bytes on disk changed.
func writeNodeFile(p nodePath, content []byte, perm os.FileMode) (bool, error) {
	existing, err := readNodeFile(p)
	if err == nil && string(existing) == string(content) {
		return false, nil
	}

	if err != nil && !os.IsNotExist(err) {
		return false, err
	}

	dir, name := path.Split(p.rel)

	return true, p.withBase(func(basefd int) error {
		if err := p.mkdirAll(basefd, dir); err != nil {
			return err
		}

		dirfd, err := p.openIn(basefd, dir, unix.O_RDONLY|unix.O_DIRECTORY, 0)
		if err != nil {
			return p.pathError("open", err)
		}
		defer unix.Close(dirfd) //nolint:errcheck // directory descriptor

		return replaceIn(dirfd, name, content, perm, p.inNode)
	})
}

// replaceIn writes content to a new file in dirfd and renames it over name, so
// readers see the old or the new bytes and a link at name is replaced, not
// followed.
func replaceIn(dirfd int, name string, content []byte, perm os.FileMode, inNode string) error {
	suffix := make([]byte, 6)
	if _, err := rand.Read(suffix); err != nil {
		return err
	}

	tmp := ".registry-auth-" + hex.EncodeToString(suffix)

	fd, err := unix.Openat(dirfd, tmp, unix.O_CREAT|unix.O_EXCL|unix.O_WRONLY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0o600)
	if err != nil {
		return &os.PathError{Op: "create", Path: inNode, Err: err}
	}

	f := os.NewFile(uintptr(fd), tmp)
	renamed := false

	defer func() {
		if !renamed {
			_ = unix.Unlinkat(dirfd, tmp, 0) //nolint:errcheck // best-effort cleanup
		}
	}()

	if _, err := f.Write(content); err != nil {
		f.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := f.Chmod(perm); err != nil {
		f.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := f.Sync(); err != nil {
		f.Close() //nolint:errcheck // best-effort cleanup

		return err
	}

	if err := f.Close(); err != nil {
		return err
	}

	if err := unix.Renameat(dirfd, tmp, dirfd, name); err != nil {
		return &os.PathError{Op: "rename", Path: inNode, Err: err}
	}

	renamed = true

	return unix.Fsync(dirfd)
}

// mkdirAll creates each missing directory of rel below basefd.
func (p nodePath) mkdirAll(basefd int, rel string) error {
	current := ""

	for _, part := range splitPath(rel) {
		next := path.Join(current, part)

		fd, err := p.openIn(basefd, next, unix.O_PATH|unix.O_DIRECTORY, 0)
		if err == nil {
			unix.Close(fd) //nolint:errcheck // probe descriptor

			current = next

			continue
		}

		if !errors.Is(err, unix.ENOENT) {
			return p.pathError("mkdir", err)
		}

		parent, err := p.openIn(basefd, current, unix.O_PATH|unix.O_DIRECTORY, 0)
		if err != nil {
			return &os.PathError{Op: "open", Path: current, Err: err}
		}

		err = unix.Mkdirat(parent, part, 0o755)
		unix.Close(parent) //nolint:errcheck // parent descriptor

		if err != nil && !errors.Is(err, unix.EEXIST) {
			return &os.PathError{Op: "mkdir", Path: next, Err: err}
		}

		current = next
	}

	return nil
}

// removeNodeFile removes the file at p. A link at p is removed, not followed.
func removeNodeFile(p nodePath) error {
	dir, name := path.Split(p.rel)

	return p.withBase(func(basefd int) error {
		dirfd, err := p.openIn(basefd, dir, unix.O_PATH|unix.O_DIRECTORY, 0)
		if err != nil {
			return p.pathError("remove", err)
		}
		defer unix.Close(dirfd) //nolint:errcheck // directory descriptor

		if err := unix.Unlinkat(dirfd, name, 0); err != nil {
			return &os.PathError{Op: "remove", Path: p.inNode, Err: err}
		}

		return nil
	})
}

func splitPath(rel string) []string {
	clean := strings.Trim(path.Clean("/"+rel), "/")
	if clean == "" {
		return nil
	}

	return strings.Split(clean, "/")
}
