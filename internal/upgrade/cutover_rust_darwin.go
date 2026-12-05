package upgrade

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"golang.org/x/sys/unix"
)

const (
	cutoverJournal   = ".swarm-go-cutover-intent.json"
	cutoverLock      = ".swarm-go-launcher.lock"
	parkedGo         = ".swarm-go-rollback"
	parkedRemote     = ".swarm-go-remote-rollback"
	rustMarker       = ".swarm-go-cutover.json"
	rustRollbackSeal = ".swarm-go-rollback-seal"
)

type goCutoverBinding struct {
	Schema   int    `json:"schema"`
	Launcher string `json:"launcher"`
	State    string `json:"state"`
	StateDev uint64 `json:"state_dev"`
	StateIno uint64 `json:"state_ino"`
}

type cutoverIntent struct {
	Binding    goCutoverBinding `json:"binding"`
	Prefix     string           `json:"prefix"`
	Generation string           `json:"generation"`
	RustHash   string           `json:"rust_sha256"`
	GoHash     string           `json:"go_sha256"`
	RemoteHash string           `json:"remote_sha256,omitempty"`
}

// HoldGoLauncher keeps commands already owned by this Go install from
// overlapping the switch. The parked executable remains a recovery tool.
func HoldGoLauncher(args []string) (*os.File, error) {
	exe, err := os.Executable()
	if err != nil {
		return nil, err
	}
	name := filepath.Base(exe)
	if len(args) == 1 && (args[0] == "version" || args[0] == "--version" || args[0] == "--help" || args[0] == "-h") {
		return nil, nil
	}
	if len(args) > 0 && args[0] == "upgrade" && IsRustCutoverInvocation(args[1:]) {
		return nil, nil
	}
	if name == parkedGo || name == parkedRemote {
		return nil, errors.New("the Go executable is parked for Rust rollback")
	}
	bin := filepath.Dir(exe)
	info, err := os.Lstat(bin)
	if err != nil || !privateCutoverDir(info) || (name != "swarm" && name != "swarm-remote") {
		// Resolve ordinary aliases only when the lexical path is not the
		// candidate installation. Its path must still fence a just-exec'd Go image.
		physical, err := filepath.EvalSymlinks(exe)
		if err != nil {
			return nil, err
		}
		name = filepath.Base(physical)
		if name == parkedGo || name == parkedRemote {
			return nil, errors.New("the Go executable is parked for Rust rollback")
		}
		bin = filepath.Dir(physical)
		info, err = os.Lstat(bin)
		if err != nil || !privateCutoverDir(info) || (name != "swarm" && name != "swarm-remote") {
			return nil, nil
		}
	}
	lock, err := cutoverFileLock(filepath.Join(bin, cutoverLock), true, unix.LOCK_SH)
	if err != nil {
		return nil, err
	}
	if err := pathAbsent(filepath.Join(bin, cutoverJournal)); err != nil {
		_ = lock.Close()
		return nil, errors.New("the Go launcher is fenced by a pending or active Rust cutover; use the recorded rollback launcher")
	}
	return lock, nil
}

func CutoverRust(opts RustCutover) (RustCutoverResult, error) {
	return cutoverRust(opts, VerifyChecksums, checkCutoverLaunchd, nil)
}

func cutoverRust(opts RustCutover, verify func([]byte, []byte) error, serviceCheck func(string) error, beforeSwap func() error) (RustCutoverResult, error) {
	if owner := ClassifyOwner(opts.BinPath); owner != OwnerSelf {
		return RustCutoverResult{}, fmt.Errorf("the Rust cutover requires a self-managed Go launcher (found %s)", owner)
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return RustCutoverResult{}, err
	}
	homeDir, err := canonicalCutoverDir(home)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = homeDir.Close() }()
	if name := filepath.Base(opts.BinPath); name != "swarm" && name != parkedGo {
		return RustCutoverResult{}, errors.New("use the installed Go launcher or its reserved rollback executable")
	}
	bin := filepath.Dir(opts.BinPath)
	if !belowCutoverHome(home, bin) || !belowCutoverHome(home, opts.StateDir) {
		return RustCutoverResult{}, errors.New("cutover launcher and state must be inside the same private HOME")
	}
	binDir, err := canonicalCutoverDir(bin)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = binDir.Close() }()
	stateDir, err := canonicalCutoverDir(opts.StateDir)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = stateDir.Close() }()
	if opts.LockPath != filepath.Join(opts.StateDir, "daemon.lock") || opts.SocketPath != filepath.Join(opts.StateDir, "daemon.sock") {
		return RustCutoverResult{}, errors.New("cutover requires the canonical Go daemon socket and lock")
	}
	state, err := stateDir.Stat()
	if err != nil {
		return RustCutoverResult{}, err
	}
	stat := state.Sys().(*syscall.Stat_t)
	launcher, parked := filepath.Join(bin, "swarm"), filepath.Join(bin, parkedGo)
	binding := goCutoverBinding{Schema: 1, Launcher: launcher, State: opts.StateDir, StateDev: uint64(stat.Dev), StateIno: stat.Ino}
	planPath := filepath.Join(bin, cutoverJournal)
	lock, err := cutoverFileLock(filepath.Join(bin, cutoverLock), true, unix.LOCK_EX)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = lock.Close() }()
	legacy, err := cutoverFileLock(filepath.Join(opts.StateDir, "upgrade.lock"), true, unix.LOCK_EX)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = legacy.Close() }()
	var plan cutoverIntent
	hasPlan, err := readCutoverJSON(planPath, &plan)
	if err != nil {
		return RustCutoverResult{}, err
	}
	if hasPlan {
		if plan.Binding != binding || (opts.RustPrefix != "" && opts.RustPrefix != plan.Prefix) {
			return RustCutoverResult{}, errors.New("cutover intent belongs to a different installation or state")
		}
		opts.RustPrefix = plan.Prefix
	} else if opts.Rollback || opts.BinPath != launcher {
		return RustCutoverResult{}, errors.New("no existing Rust cutover intent")
	}
	if !belowCutoverHome(home, opts.RustPrefix) || opts.RustPrefix == bin || opts.RustPrefix == opts.StateDir ||
		belowCutoverHome(bin, opts.RustPrefix) || belowCutoverHome(opts.StateDir, opts.RustPrefix) {
		return RustCutoverResult{}, errors.New("managed Rust prefix must be separate and inside the same private HOME")
	}
	prefixDir, err := canonicalCutoverDir(opts.RustPrefix)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = prefixDir.Close() }()
	markerPath := filepath.Join(opts.RustPrefix, rustMarker)
	var existing goCutoverBinding
	hasMarker, err := readCutoverJSON(markerPath, &existing)
	if err != nil || (hasMarker && existing != binding) {
		return RustCutoverResult{}, errors.New("the Rust cutover marker is unreadable or bound to another install")
	}
	for _, name := range []string{"admin.lock", "writers.lock"} {
		lease, err := cutoverFileLock(filepath.Join(opts.RustPrefix, name), false, unix.LOCK_EX)
		if err != nil {
			return RustCutoverResult{}, err
		}
		defer func() { _ = lease.Close() }()
	}
	if err := serviceCheck(home); err != nil {
		return RustCutoverResult{}, err
	}
	if err := requireEmptyDir(filepath.Join(opts.RustPrefix, "inflight")); err != nil {
		return RustCutoverResult{}, err
	}
	rustLauncher := filepath.Join(opts.RustPrefix, "swarm")
	activeRust := exactCutoverLink(launcher, rustLauncher)
	if opts.Rollback {
		if !hasMarker && activeRust {
			return RustCutoverResult{}, errors.New("active Rust launcher is missing its installation binding")
		}
	} else {
		prepared, err := prepareRust(opts.Dist, "", verify)
		if err != nil {
			return RustCutoverResult{}, err
		}
		generation := prepared.Version + "-" + prepared.Source
		if hasPlan && (plan.Generation != generation || plan.RustHash != prepared.members["swarm"]) {
			return RustCutoverResult{}, errors.New("the signed release differs from the recorded intent")
		}
		if err := verifyCutoverSlot(opts.RustPrefix, generation, prepared.members); err != nil {
			return RustCutoverResult{}, err
		}
		if err := verifyPinnedCutoverKey(opts.RustPrefix, prepared); err != nil {
			return RustCutoverResult{}, err
		}
		if !hasPlan {
			if ClassifyOwner(launcher) != OwnerSelf {
				return RustCutoverResult{}, errors.New("cutover requires a self-managed Go launcher")
			}
			goHash, err := cutoverHash(launcher)
			if err != nil {
				return RustCutoverResult{}, err
			}
			remoteHash, err := cutoverHash(filepath.Join(bin, "swarm-remote"))
			if err != nil && !errors.Is(err, os.ErrNotExist) {
				return RustCutoverResult{}, err
			}
			plan = cutoverIntent{Binding: binding, Prefix: opts.RustPrefix, Generation: generation, RustHash: prepared.members["swarm"], GoHash: goHash, RemoteHash: remoteHash}
		}
		if !hasMarker {
			if err := requireEmptyDir(filepath.Join(opts.RustPrefix, "effects")); err != nil {
				return RustCutoverResult{}, err
			}
		}
		if next := filepath.Join(opts.RustPrefix, "staged.json"); !hasMarker {
			if err := pathAbsent(next); err != nil {
				return RustCutoverResult{}, err
			}
		}
		if !activeRust {
			if err := inspectCutoverState(rustLauncher, opts); err != nil {
				return RustCutoverResult{}, err
			}
		}
	}
	daemon, err := cutoverFileLock(opts.LockPath, false, unix.LOCK_EX)
	if err != nil {
		return RustCutoverResult{}, err
	}
	defer func() { _ = daemon.Close() }()
	rustStateLease, err := cutoverFileLock(filepath.Join(opts.StateDir, ".rust-state-writer.lock"), false, unix.LOCK_EX)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return RustCutoverResult{}, err
	}
	if rustStateLease != nil {
		defer func() { _ = rustStateLease.Close() }()
	}
	if err := checkCutoverSocket(opts.SocketPath, opts.Rollback); err != nil {
		return RustCutoverResult{}, err
	}
	if err := pathAbsent(filepath.Join(opts.StateDir, "daemon.pid")); err != nil {
		return RustCutoverResult{}, err
	}
	if activeRust {
		current, err := filepath.EvalSymlinks(rustLauncher)
		if err != nil || filepath.Base(filepath.Dir(current)) != plan.Generation || current != filepath.Join(opts.RustPrefix, "releases", plan.Generation, "swarm") {
			return RustCutoverResult{}, errors.New("managed Rust route has changed since cutover")
		}
		if err := matchCutoverHash(current, plan.RustHash); err != nil {
			return RustCutoverResult{}, err
		}
		if err := matchCutoverHash(parked, plan.GoHash); err != nil {
			return RustCutoverResult{}, err
		}
	} else if err := matchCutoverHash(launcher, plan.GoHash); err != nil {
		return RustCutoverResult{}, err
	}
	if err := checkCutoverDirectories(binDir, stateDir, prefixDir); err != nil {
		return RustCutoverResult{}, err
	}
	var sealed bool
	if hasMarker {
		sealed, err = readCutoverSeal(prefixDir)
	} else {
		err = pathAbsent(filepath.Join(opts.RustPrefix, rustRollbackSeal))
	}
	if err != nil {
		return RustCutoverResult{}, err
	}
	if opts.Rollback {
		if activeRust {
			if err := requireRollbackSeal(opts.RustPrefix, sealed); err != nil {
				return RustCutoverResult{}, err
			}
			if err := exchangeGoLauncher(binDir); err != nil {
				return RustCutoverResult{}, err
			}
		}
		if err := moveGoCompanion(binDir, bin, plan.RemoteHash, true); err != nil {
			return RustCutoverResult{}, err
		}
		if exactCutoverLink(parked, rustLauncher) {
			if err := os.Remove(parked); err != nil {
				return RustCutoverResult{}, err
			}
		}
		if err := removeCutoverSeal(prefixDir, sealed); err != nil {
			return RustCutoverResult{}, err
		}
		if err := os.Remove(planPath); err != nil {
			return RustCutoverResult{}, err
		}
		return RustCutoverResult{Outcome: "rolled-back", Launcher: launcher}, binDir.Sync()
	}
	if activeRust {
		if !hasPlan || !hasMarker {
			return RustCutoverResult{}, errors.New("published route is missing its durable intent or binding")
		}
		return RustCutoverResult{Outcome: "active", Launcher: launcher, RollbackLauncher: parked}, binDir.Sync()
	}
	if !exactCutoverLink(parked, rustLauncher) {
		if err := pathAbsent(parked); err != nil {
			return RustCutoverResult{}, err
		}
	}
	if !hasPlan {
		if err := publishCutoverJSON(binDir, planPath, plan); err != nil {
			return RustCutoverResult{}, err
		}
	}
	if !hasMarker {
		if err := publishCutoverJSON(prefixDir, markerPath, binding); err != nil {
			return RustCutoverResult{}, err
		}
	}
	if err := removeCutoverSeal(prefixDir, sealed); err != nil {
		return RustCutoverResult{}, err
	}
	if !exactCutoverLink(parked, rustLauncher) {
		if err := os.Symlink(rustLauncher, parked); err != nil {
			return RustCutoverResult{}, err
		}
	}
	if err := binDir.Sync(); err != nil {
		return RustCutoverResult{}, err
	}
	if err := moveGoCompanion(binDir, bin, plan.RemoteHash, false); err != nil {
		return RustCutoverResult{}, err
	}
	if beforeSwap != nil {
		if err := beforeSwap(); err != nil {
			return RustCutoverResult{}, err
		}
	}
	if err := checkCutoverDirectories(binDir, stateDir, prefixDir); err != nil {
		return RustCutoverResult{}, err
	}
	return RustCutoverResult{Outcome: "active", Launcher: launcher, RollbackLauncher: parked}, exchangeGoLauncher(binDir)
}

func checkCutoverDirectories(dirs ...*os.File) error {
	for _, dir := range dirs {
		held, err := dir.Stat()
		if err != nil {
			return err
		}
		current, err := os.Lstat(dir.Name())
		if err != nil || !privateCutoverDir(current) || !os.SameFile(held, current) {
			return fmt.Errorf("cutover directory changed: %s", dir.Name())
		}
	}
	return nil
}

func checkCutoverSocket(path string, rollback bool) error {
	info, err := os.Lstat(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	if rollback && info.Mode()&os.ModeSocket != 0 &&
		info.Sys().(*syscall.Stat_t).Uid == uint32(os.Geteuid()) && info.Mode().Perm()&0o077 == 0 {
		conn, err := net.DialTimeout("unix", path, time.Second)
		if err == nil {
			_ = conn.Close()
		}
		if errors.Is(err, unix.ECONNREFUSED) {
			return nil
		}
	}
	return fmt.Errorf("a daemon socket still occupies %s", path)
}

func privateCutoverDir(info os.FileInfo) bool {
	return info.IsDir() && info.Mode().Perm()&0o077 == 0 && info.Sys().(*syscall.Stat_t).Uid == uint32(os.Geteuid())
}

func belowCutoverHome(home, path string) bool {
	return filepath.IsAbs(path) && filepath.Clean(path) == path && strings.HasPrefix(path, home+string(filepath.Separator))
}

func canonicalCutoverDir(path string) (*os.File, error) {
	if !filepath.IsAbs(path) || filepath.Clean(path) != path {
		return nil, errors.New("cutover requires canonical absolute paths")
	}
	for parent := path; ; parent = filepath.Dir(parent) {
		info, err := os.Lstat(parent)
		if err != nil {
			return nil, err
		}
		uid := info.Sys().(*syscall.Stat_t).Uid
		safe := (uid == 0 || uid == uint32(os.Geteuid())) && (info.Mode().Perm()&0o022 == 0 || uid == 0 && info.Mode()&os.ModeSticky != 0)
		if !info.IsDir() || !safe || parent == path && !privateCutoverDir(info) {
			return nil, fmt.Errorf("unsafe cutover directory %s", parent)
		}
		if parent == "/" {
			break
		}
	}
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_DIRECTORY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
	if err != nil {
		return nil, err
	}
	f := os.NewFile(uintptr(fd), path)
	info, err := f.Stat()
	if err != nil || !privateCutoverDir(info) {
		_ = f.Close()
		return nil, fmt.Errorf("invalid private directory %s", path)
	}
	return f, nil
}

func cutoverFileLock(path string, create bool, mode int) (*os.File, error) {
	flags := unix.O_RDONLY | unix.O_NOFOLLOW | unix.O_NONBLOCK | unix.O_CLOEXEC
	if create {
		flags |= unix.O_CREAT | unix.O_RDWR
	}
	fd, err := unix.Open(path, flags, 0o600)
	if err != nil {
		return nil, err
	}
	f := os.NewFile(uintptr(fd), path)
	info, err := f.Stat()
	if err != nil || !privateCutoverFile(info) || info.Mode().Perm() != 0o600 {
		_ = f.Close()
		return nil, fmt.Errorf("unsafe cutover lock %s", path)
	}
	if err := unix.Flock(fd, mode|unix.LOCK_NB); err != nil {
		_ = f.Close()
		return nil, fmt.Errorf("cutover custody busy at %s: %w", path, err)
	}
	onDisk, err := os.Lstat(path)
	if err != nil || !os.SameFile(info, onDisk) {
		_ = f.Close()
		return nil, fmt.Errorf("cutover lock was replaced at %s", path)
	}
	return f, nil
}

func privateCutoverFile(info os.FileInfo) bool {
	stat := info.Sys().(*syscall.Stat_t)
	return info.Mode().IsRegular() && info.Mode().Perm()&0o022 == 0 && stat.Nlink == 1 && stat.Uid == uint32(os.Geteuid())
}

func cutoverHash(path string) (string, error) {
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if err != nil {
		return "", err
	}
	f := os.NewFile(uintptr(fd), path)
	defer func() { _ = f.Close() }()
	info, err := f.Stat()
	if err != nil || !privateCutoverFile(info) || info.Size() > rustContentLimit {
		return "", fmt.Errorf("unsafe signed or parked file %s", path)
	}
	sum := sha256.New()
	n, err := io.Copy(sum, io.LimitReader(f, rustContentLimit+1))
	if err != nil || n != info.Size() {
		return "", fmt.Errorf("file changed while hashing %s", path)
	}
	return fmt.Sprintf("%x", sum.Sum(nil)), nil
}

func matchCutoverHash(path, want string) error {
	got, err := cutoverHash(path)
	if err != nil {
		return err
	}
	if got != want {
		return fmt.Errorf("unexpected cutover digest at %s", path)
	}
	return nil
}

func exactCutoverLink(path, target string) bool {
	got, err := os.Readlink(path)
	return err == nil && got == target
}

func pathAbsent(path string) error {
	_, err := os.Lstat(path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	return fmt.Errorf("cutover requires this path to be absent: %s", path)
}

func requireEmptyDir(path string) error {
	read, err := canonicalCutoverDir(path)
	if err != nil {
		return err
	}
	defer func() { _ = read.Close() }()
	if _, err = read.Readdirnames(1); err == io.EOF {
		return nil
	}
	if err != nil {
		return err
	}
	return fmt.Errorf("cutover requires empty %s", path)
}

func readCutoverJSON(path string, target any) (bool, error) {
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	f := os.NewFile(uintptr(fd), path)
	defer func() { _ = f.Close() }()
	info, err := f.Stat()
	if err != nil || !privateCutoverFile(info) || info.Mode().Perm() != 0o600 || info.Size() > 16384 {
		return false, fmt.Errorf("unsafe cutover record %s", path)
	}
	raw, err := io.ReadAll(io.LimitReader(f, 16385))
	if err != nil {
		return false, err
	}
	return true, json.Unmarshal(raw, target)
}

func publishCutoverJSON(dir *os.File, path string, value any) error {
	raw, err := json.Marshal(value)
	if err != nil {
		return err
	}
	name := ".cutover-write-" + rand.Text()
	fd, err := unix.Openat(int(dir.Fd()), name, unix.O_WRONLY|unix.O_CREAT|unix.O_EXCL|unix.O_CLOEXEC, 0o600)
	if err != nil {
		return err
	}
	f := os.NewFile(uintptr(fd), name)
	defer func() { _ = unix.Unlinkat(int(dir.Fd()), name, 0) }()
	_, writeErr := f.Write(append(raw, '\n'))
	if err := errors.Join(writeErr, f.Sync(), f.Close()); err != nil {
		return err
	}
	if err := unix.RenameatxNp(int(dir.Fd()), name, int(dir.Fd()), filepath.Base(path), unix.RENAME_EXCL); err != nil {
		return err
	}
	return dir.Sync()
}

func exchangeGoLauncher(dir *os.File) error {
	fd := int(dir.Fd())
	if err := unix.RenameatxNp(fd, "swarm", fd, parkedGo, unix.RENAME_SWAP); err != nil {
		return err
	}
	if err := dir.Sync(); err != nil {
		return fmt.Errorf("launcher switched but directory sync failed; inspect and retry: %w", err)
	}
	return nil
}

func moveGoCompanion(dir *os.File, bin, digest string, back bool) error {
	from, to := "swarm-remote", parkedRemote
	if back {
		from, to = to, from
	}
	source, destination := filepath.Join(bin, from), filepath.Join(bin, to)
	if digest == "" {
		return errors.Join(pathAbsent(source), pathAbsent(destination))
	}
	if err := matchCutoverHash(source, digest); errors.Is(err, os.ErrNotExist) {
		return matchCutoverHash(destination, digest)
	} else if err != nil {
		return err
	}
	if err := pathAbsent(destination); err != nil {
		return err
	}
	fd := int(dir.Fd())
	if err := unix.RenameatxNp(fd, from, fd, to, unix.RENAME_EXCL); err != nil {
		return err
	}
	return dir.Sync()
}

func readCutoverSeal(prefix *os.File) (bool, error) {
	fd, err := unix.Openat(int(prefix.Fd()), rustRollbackSeal, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("open Rust rollback seal: %w", err)
	}
	f := os.NewFile(uintptr(fd), rustRollbackSeal)
	defer func() { _ = f.Close() }()
	info, err := f.Stat()
	if err != nil || !privateCutoverFile(info) || info.Mode() != 0o600 || info.Size() != 2 {
		return false, errors.New("unsafe Rust rollback seal")
	}
	raw, err := io.ReadAll(io.LimitReader(f, 3))
	if err != nil || string(raw) != "1\n" {
		return false, errors.New("invalid Rust rollback seal")
	}
	return true, nil
}

func removeCutoverSeal(prefix *os.File, sealed bool) error {
	if !sealed {
		return nil
	}
	if err := unix.Unlinkat(int(prefix.Fd()), rustRollbackSeal, 0); err != nil {
		return err
	}
	return prefix.Sync()
}

func requireRollbackSeal(prefix string, sealed bool) error {
	effects, err := canonicalCutoverDir(filepath.Join(prefix, "effects"))
	if err != nil {
		return err
	}
	_, err = effects.Readdirnames(1)
	_ = effects.Close()
	if err == io.EOF {
		return nil
	}
	if err != nil {
		return err
	}
	if sealed {
		return nil
	}
	return errors.New("the Rust prefix has admitted writers; seal the drained state with swarm upgrade seal-go-rollback before rollback")
}

func verifyPinnedCutoverKey(prefix string, prepared RustPreparation) error {
	dir, err := canonicalCutoverDir(prefix)
	if err != nil {
		return err
	}
	defer func() { _ = dir.Close() }()
	raw, err := readRustAsset(dir, "public.pem", 4096)
	if err != nil {
		return err
	}
	block, _ := pem.Decode(raw)
	if block == nil || block.Type != "PUBLIC KEY" {
		return errors.New("invalid managed Rust public key")
	}
	key, err := x509.ParsePKIXPublicKey(block.Bytes)
	pub, valid := key.(ed25519.PublicKey)
	sig, decodeErr := base64.StdEncoding.DecodeString(strings.TrimSpace(string(prepared.signature)))
	if err != nil || !valid || decodeErr != nil || !ed25519.Verify(pub, prepared.checksums, sig) {
		return errors.New("installed Rust trust key does not verify the selected archive")
	}
	return nil
}

func verifyCutoverSlot(prefix, generation string, members map[string]string) error {
	root := filepath.Join(prefix, "releases", generation)
	launcher := filepath.Join(prefix, "swarm")
	if !exactCutoverLink(launcher, "current/swarm") {
		return errors.New("expected the native managed Rust launcher")
	}
	target, err := filepath.EvalSymlinks(launcher)
	if err != nil || target != filepath.Join(root, "swarm") {
		return errors.New("the managed launcher does not select the verified release")
	}
	for _, name := range []string{".swarm-managed", "public.pem"} {
		info, err := os.Lstat(filepath.Join(prefix, name))
		if err != nil || !privateCutoverFile(info) {
			return fmt.Errorf("unsafe managed prefix entry %s", name)
		}
	}
	raw, err := os.ReadFile(filepath.Join(prefix, ".swarm-managed"))
	if err != nil || string(raw) != "2\n" {
		return errors.New("expected a version-2 managed Rust prefix")
	}
	directory, err := canonicalCutoverDir(root)
	if err != nil {
		return err
	}
	defer func() { _ = directory.Close() }()
	raw, err = readRustAsset(directory, ".members.json", rustMetaLimit)
	var installed map[string]string
	if err != nil || json.Unmarshal(raw, &installed) != nil || !maps.Equal(installed, members) {
		return errors.New("the installed slot manifest differs from the verified release")
	}
	seen := make(map[string]bool, len(members))
	err = filepath.WalkDir(root, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		info, err := d.Info()
		if err != nil {
			return err
		}
		if d.IsDir() {
			if !privateCutoverDir(info) {
				return fmt.Errorf("unsafe installation slot directory %s", p)
			}
			return nil
		}
		name, err := filepath.Rel(root, p)
		if err != nil {
			return err
		}
		if name == ".members.json" {
			if !privateCutoverFile(info) {
				return errors.New("invalid managed members manifest")
			}
			return nil
		}
		digest, valid := members[name]
		if !valid {
			return fmt.Errorf("unexpected installed release file %s", name)
		}
		seen[name] = true
		return matchCutoverHash(p, digest)
	})
	if err != nil {
		return err
	}
	if len(seen) != len(members) {
		return errors.New("the managed slot is missing signed files")
	}
	return nil
}

func inspectCutoverState(rust string, opts RustCutover) error {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	cmd := exec.CommandContext(ctx, rust, "daemon", "inspect-stopped-go")
	cmd.Env = []string{"HOME=" + os.Getenv("HOME"), "PATH=/usr/bin:/bin", "SWARM_DAEMON_STATE=" + opts.StateDir, "SWARM_DAEMON_SOCK=" + opts.SocketPath, "SWARM_DAEMON_LOCK=" + opts.LockPath}
	raw, err := cmd.Output()
	if err != nil {
		var failure *exec.ExitError
		if errors.As(err, &failure) {
			return fmt.Errorf("signed Rust cannot inspect the stopped Go state: %s", strings.TrimSpace(string(failure.Stderr)))
		}
		return fmt.Errorf("inspect stopped Go state: %w", err)
	}
	var report struct {
		Scope    string `json:"scope"`
		Sessions []struct {
			Resume string `json:"resume"`
		} `json:"sessions"`
	}
	if err := json.Unmarshal(raw, &report); err != nil || report.Scope != "stopped_go_roster" || report.Sessions == nil {
		return errors.New("the signed Rust inspector returned no qualified stopped roster")
	}
	for _, row := range report.Sessions {
		if row.Resume != "requires_native_proof" && row.Resume != "qualified_native_resume" {
			return errors.New("a stopped session still requires the original Go owner")
		}
	}
	return nil
}

func checkCutoverLaunchd(home string) error {
	labels := []string{"com.swarm.upgrade", "com.swarm.schedule", "com.swarm.discord", "com.swarm.remote", "com.swarm.voice", "com.swarm.relay", "com.swarm.relay-tls"}
	agents := filepath.Join(home, "Library", "LaunchAgents")
	entries, err := os.ReadDir(agents)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	for _, entry := range entries {
		if filepath.Ext(entry.Name()) == ".plist" {
			return fmt.Errorf("an autostart plist is still present in the cutover scope: %s", entry.Name())
		}
	}
	for _, label := range labels {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		output, err := exec.CommandContext(ctx, "/bin/launchctl", "print", "gui/"+strconv.Itoa(os.Getuid())+"/"+label).CombinedOutput()
		cancel()
		if err == nil {
			// Other separate home installations may keep their independent jobs.
			if strings.Contains(string(output), home) {
				return fmt.Errorf("launchd still owns %s for this installation", label)
			}
			continue
		}
		var failure *exec.ExitError
		if !errors.As(err, &failure) || failure.ExitCode() != 113 {
			return fmt.Errorf("cannot determine custody of launchd job %s: %w", label, err)
		}
	}
	return nil
}
