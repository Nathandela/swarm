// Command worker_mail_oracle drives the pinned Go mailbox in isolated parity fixtures.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/Nathandela/swarm/internal/protocol/schema"
	"github.com/Nathandela/swarm/internal/workermail"
	bolt "go.etcd.io/bbolt"
)

func equalBuckets(a, b *bolt.Bucket) bool {
	if a.Sequence() != b.Sequence() {
		return false
	}
	ac, bc := a.Cursor(), b.Cursor()
	k, v := ac.First()
	x, y := bc.First()
	for k != nil && x != nil {
		if !bytes.Equal(k, x) || (v == nil) != (y == nil) || !bytes.Equal(v, y) {
			return false
		}
		if v == nil && !equalBuckets(a.Bucket(k), b.Bucket(x)) {
			return false
		}
		k, v = ac.Next()
		x, y = bc.Next()
	}
	return k == nil && x == nil
}

// The only destination is a newly created directory in the synthetic fixture.
func compactFixture(root string) error {
	info, err := os.Lstat(root)
	if err != nil || !info.IsDir() || info.Mode().Perm() != 0700 ||
		!filepath.IsAbs(root) || root != os.TempDir() || !strings.HasPrefix(filepath.Base(root), "mail-gc-") {
		return errors.New("expected private mailbox fixture")
	}
	read := &bolt.Options{ReadOnly: true, Timeout: time.Second, OpenFile: func(path string, _ int, _ os.FileMode) (*os.File, error) {
		f, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
		if err != nil {
			return nil, err
		}
		info, err := f.Stat()
		if err != nil {
			f.Close()
			return nil, err
		}
		stat, ok := info.Sys().(*syscall.Stat_t)
		if !ok || !info.Mode().IsRegular() || info.Mode().Perm() != 0600 || int(stat.Uid) != os.Geteuid() || stat.Nlink != 1 {
			f.Close()
			return nil, errors.New("expected private mailbox file")
		}
		return f, nil
	}}
	src, err := bolt.Open(filepath.Join(root, "dispatcher-mail.db"), 0600, read)
	if err != nil {
		return err
	}
	defer src.Close()
	dir := filepath.Join(root, "compacted")
	if err := os.Mkdir(dir, 0700); err != nil {
		return err
	}
	path := filepath.Join(dir, "dispatcher-mail.db")
	dst, err := bolt.Open(path, 0600, &bolt.Options{OpenFile: func(path string, flags int, mode os.FileMode) (*os.File, error) {
		return os.OpenFile(path, flags|os.O_EXCL, mode)
	}})
	if err != nil {
		return err
	}
	err = bolt.Compact(dst, src, 4<<20)
	if closeErr := dst.Close(); err != nil || closeErr != nil {
		return errors.Join(err, closeErr)
	}
	reopened, err := bolt.Open(path, 0600, read)
	if err != nil {
		return err
	}
	defer reopened.Close()
	return src.View(func(a *bolt.Tx) error {
		return reopened.View(func(b *bolt.Tx) error {
			if !equalBuckets(a.Cursor().Bucket(), b.Cursor().Bucket()) {
				return errors.New("compacted fixture differs")
			}
			return nil
		})
	})
}

func main() {
	if len(os.Args) != 3 {
		os.Exit(2)
	}
	var input struct {
		Binding        workermail.Binding
		ID, Kind, Text string
		FileID         string
		Paths          []string
	}
	if err := json.NewDecoder(os.Stdin).Decode(&input); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	var out any
	var err error
	switch os.Args[1] {
	case "compact-fixture":
		err = compactFixture(os.Args[2])
	case "submit":
		var files []workermail.FileSubmission
		if len(input.Paths) > 0 {
			files, err = workermail.CaptureFiles(input.Binding.Project, input.Paths)
		}
		if err == nil {
			var note workermail.Note
			note, err = workermail.Submit(os.Args[2], input.Binding, input.ID, input.Kind, input.Text, true, files...)
			out = note
			if len(files) != 0 {
				out = struct {
					workermail.Note
					Files []schema.PublicationFile
				}{note, note.Files}
			}
		}
	case "lookup":
		out, err = workermail.Lookup(os.Args[2], input.Binding, input.ID)
	case "read-file":
		out, err = workermail.ReadFile(os.Args[2], input.Binding, input.ID, input.FileID)
	case "pending":
		out, err = workermail.Pending(os.Args[2], input.Binding.Discussion)
	default:
		os.Exit(2)
	}
	if err == nil {
		err = json.NewEncoder(os.Stdout).Encode(out)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
