package upgrade

import (
	"archive/tar"
	"compress/gzip"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"golang.org/x/sys/unix"
)

func cutoverFixture(t *testing.T) (RustCutover, func([]byte, []byte) error) {
	t.Helper()
	home, err := os.MkdirTemp("/private/tmp", "ct-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(home) })
	t.Setenv("HOME", home)
	t.Setenv("GOBIN", "")
	t.Setenv("GOPATH", "")
	bin, state, prefix := filepath.Join(home, "bin"), filepath.Join(home, "state"), filepath.Join(home, "rust")
	kit, verify, pub := fixtureRustRelease(t, testRustSource, []byte("#!/bin/sh\necho '{\"scope\":\"stopped_go_roster\",\"sessions\":[]}'\n"))
	generation := "0.1.0-" + testRustSource
	slot := filepath.Join(prefix, "releases", generation)
	for _, path := range []string{bin, state, slot, filepath.Join(prefix, "inflight"), filepath.Join(prefix, "effects"), filepath.Join(prefix, "current")} {
		if err := os.MkdirAll(path, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	for path, data := range map[string]string{
		filepath.Join(bin, "swarm"):             "old Go executable",
		filepath.Join(bin, "swarm-remote"):      "old Go gateway",
		filepath.Join(state, "daemon.lock"):     "",
		filepath.Join(prefix, ".swarm-managed"): "2\n",
		filepath.Join(prefix, "admin.lock"):     "",
		filepath.Join(prefix, "writers.lock"):   "",
	} {
		if err := os.WriteFile(path, []byte(data), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	for link, target := range map[string]string{filepath.Join(prefix, "swarm"): "current/swarm", filepath.Join(prefix, "current", "swarm"): filepath.Join(slot, "swarm")} {
		if err := os.Symlink(target, link); err != nil {
			t.Fatal(err)
		}
	}
	key, err := x509.MarshalPKIXPublicKey(pub)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(prefix, "public.pem"), pem.EncodeToMemory(&pem.Block{Type: "PUBLIC KEY", Bytes: key}), 0o600); err != nil {
		t.Fatal(err)
	}
	f, err := os.Open(filepath.Join(kit, testRustArchive))
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = f.Close() }()
	z, err := gzip.NewReader(f)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = z.Close() }()
	a := tar.NewReader(z)
	for {
		header, err := a.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			t.Fatal(err)
		}
		data, err := io.ReadAll(a)
		if err != nil {
			t.Fatal(err)
		}
		if header.Name == "files.json" {
			continue
		}
		mode := os.FileMode(0o600)
		if header.Name == "swarm" {
			mode = 0o700
		}
		if err := os.WriteFile(filepath.Join(slot, header.Name), data, mode); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range []string{rustInstaller, rustInstructions} {
		raw, err := os.ReadFile(filepath.Join(kit, name))
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(slot, name), raw, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	prepared, err := prepareRust(kit, "", verify)
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(prepared.members)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(slot, ".members.json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	return RustCutover{BinPath: filepath.Join(bin, "swarm"), StateDir: state,
		SocketPath: filepath.Join(state, "daemon.sock"), LockPath: filepath.Join(state, "daemon.lock"),
		Dist: kit, RustPrefix: prefix}, verify
}

func TestCutoverKeepsOriginalInodeAcrossInterruptedActivationAndRollback(t *testing.T) {
	opts, verifier := cutoverFixture(t)
	services := func(string) error { return nil }
	bin := filepath.Dir(opts.BinPath)
	original, err := os.Lstat(opts.BinPath)
	if err != nil {
		t.Fatal(err)
	}
	injected := errors.New("interrupted before exchange")
	if _, err := cutoverRust(opts, verifier, services, func() error { return injected }); !errors.Is(err, injected) {
		t.Fatalf("interruption: %v", err)
	}
	observed, err := os.Lstat(opts.BinPath)
	if err != nil || !os.SameFile(original, observed) {
		t.Fatalf("interrupted launcher: %v %v", observed, err)
	}
	if err := pathAbsent(filepath.Join(bin, "swarm-remote")); err != nil {
		t.Fatal(err)
	}
	out, err := cutoverRust(opts, verifier, services, nil)
	if err != nil || out.Outcome != "active" {
		t.Fatalf("retry: %+v %v", out, err)
	}
	rust := filepath.Join(opts.RustPrefix, "swarm")
	if !exactCutoverLink(opts.BinPath, rust) {
		t.Fatal("public launcher did not switch")
	}
	observed, err = os.Lstat(out.RollbackLauncher)
	if err != nil || !os.SameFile(original, observed) {
		t.Fatalf("parked launcher: %v %v", observed, err)
	}
	retryOpts := opts
	retryOpts.BinPath = out.RollbackLauncher
	if retry, err := cutoverRust(retryOpts, verifier, services, nil); err != nil || retry != out {
		t.Fatalf("active retry: %+v %v", retry, err)
	}
	rollback := RustCutover{BinPath: out.RollbackLauncher, StateDir: opts.StateDir, LockPath: opts.LockPath, SocketPath: opts.SocketPath, Rollback: true}
	seal := filepath.Join(opts.RustPrefix, rustRollbackSeal)
	if err := os.WriteFile(seal, []byte("0\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := cutoverRust(rollback, verifier, services, nil); err == nil || !strings.Contains(err.Error(), "invalid Rust rollback seal") {
		t.Fatalf("invalid seal rollback: %v", err)
	}
	if !exactCutoverLink(opts.BinPath, rust) {
		t.Fatal("invalid seal changed the active launcher")
	}
	if raw, err := os.ReadFile(seal); err != nil || string(raw) != "0\n" {
		t.Fatalf("invalid seal was replaced: %q %v", raw, err)
	}
	if err := os.Remove(seal); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(opts.RustPrefix, "effects", "changed"), []byte(""), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := cutoverRust(rollback, verifier, services, nil); err == nil || !strings.Contains(err.Error(), "seal") {
		t.Fatalf("unsealed rollback: %v", err)
	}
	if err := os.WriteFile(filepath.Join(opts.RustPrefix, rustRollbackSeal), []byte("1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: opts.SocketPath, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(opts.SocketPath, 0o600); err != nil {
		t.Fatal(err)
	}
	listener.SetUnlinkOnClose(false)
	if _, err := cutoverRust(rollback, verifier, services, nil); err == nil || !strings.Contains(err.Error(), "socket") {
		t.Fatalf("listener rollback: %v", err)
	}
	if err := listener.Close(); err != nil {
		t.Fatal(err)
	}
	if result, err := cutoverRust(rollback, verifier, services, nil); err != nil || result.Outcome != "rolled-back" {
		t.Fatalf("sealed rollback: %+v %v", result, err)
	}
	observed, err = os.Lstat(opts.BinPath)
	if err != nil || !os.SameFile(original, observed) {
		t.Fatalf("restored launcher: %v %v", observed, err)
	}
	remote, err := os.ReadFile(filepath.Join(bin, "swarm-remote"))
	if err != nil || string(remote) != "old Go gateway" {
		t.Fatalf("restored companion: %q %v", remote, err)
	}
	for _, path := range []string{filepath.Join(bin, parkedGo), filepath.Join(bin, cutoverJournal), filepath.Join(opts.RustPrefix, rustRollbackSeal)} {
		if err := pathAbsent(path); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Remove(opts.SocketPath); err != nil {
		t.Fatal(err)
	}
	if out, err := cutoverRust(opts, verifier, services, nil); err != nil || out.Outcome != "active" {
		t.Fatalf("second cutover: %+v %v", out, err)
	}
}

func TestCutoverRefusesUnknownServiceBusyDaemonAndChangedSignedFile(t *testing.T) {
	opts, verifier := cutoverFixture(t)
	loaded := errors.New("fixture service is still loaded")
	if _, err := cutoverRust(opts, verifier, func(string) error { return loaded }, nil); !errors.Is(err, loaded) {
		t.Fatalf("service custody: %v", err)
	}
	services := func(string) error { return nil }
	held, err := cutoverFileLock(opts.LockPath, false, unix.LOCK_EX)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := cutoverRust(opts, verifier, services, nil); err == nil || !strings.Contains(err.Error(), "custody busy") {
		t.Fatalf("daemon custody: %v", err)
	}
	if err := held.Close(); err != nil {
		t.Fatal(err)
	}
	slot := filepath.Join(opts.RustPrefix, "releases", "0.1.0-"+testRustSource)
	if err := os.WriteFile(filepath.Join(slot, rustInstructions), []byte("changed"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := cutoverRust(opts, verifier, services, nil); err == nil || !strings.Contains(err.Error(), "digest") {
		t.Fatalf("signed slot tamper: %v", err)
	}
	for _, path := range []string{filepath.Join(filepath.Dir(opts.BinPath), cutoverJournal), filepath.Join(opts.RustPrefix, rustMarker)} {
		if err := pathAbsent(path); err != nil {
			t.Fatal(err)
		}
	}
}

func TestCutoverRefusesSealBeforeBinding(t *testing.T) {
	opts, verifier := cutoverFixture(t)
	seal := filepath.Join(opts.RustPrefix, rustRollbackSeal)
	if err := os.WriteFile(seal, []byte("1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := cutoverRust(opts, verifier, func(string) error { return nil }, nil); err == nil || !strings.Contains(err.Error(), rustRollbackSeal) {
		t.Fatalf("unbound seal activation: %v", err)
	}
	if raw, err := os.ReadFile(seal); err != nil || string(raw) != "1\n" {
		t.Fatalf("unbound seal was replaced: %q %v", raw, err)
	}
	for _, path := range []string{filepath.Join(filepath.Dir(opts.BinPath), cutoverJournal), filepath.Join(opts.RustPrefix, rustMarker)} {
		if err := pathAbsent(path); err != nil {
			t.Fatal(err)
		}
	}
}
