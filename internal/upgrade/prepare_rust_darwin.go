package upgrade

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/rand"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strings"
	"syscall"

	"golang.org/x/sys/unix"
)

const (
	rustChannel      = "rust-native-preview"
	rustInstructions = "swarm-rust-install.md"
	rustInstaller    = "swarm-rust-install.py"
	rustMetaLimit    = 4 << 20
	rustContentLimit = 700 << 20
)

var (
	rustVersion      = regexp.MustCompile(`^[0-9]+\.[0-9]+\.[0-9]+(?:-[a-z0-9]+(?:\.[a-z0-9]+)*)?$`)
	rustSource       = regexp.MustCompile(`^[0-9a-f]{40}$`)
	rustChecksumLine = regexp.MustCompile(`^([0-9a-f]{64})  ([a-zA-Z0-9._-]+)$`)
)

// PrepareRust verifies a local release with the existing release trust root.
// An empty stage path verifies without creating any files.
func PrepareRust(dist, stage string) (RustPreparation, error) {
	return prepareRust(dist, stage, VerifyChecksums)
}

func prepareRust(dist, stage string, verify func([]byte, []byte) error) (RustPreparation, error) {
	dir, err := os.OpenRoot(dist)
	if err != nil {
		return RustPreparation{}, err
	}
	defer func() { _ = dir.Close() }()
	parent, err := dir.Open(".")
	if err != nil {
		return RustPreparation{}, err
	}
	defer func() { _ = parent.Close() }()

	bundle := make(map[string][]byte)
	read := func(name string, limit int64) error {
		data, err := readRustAsset(parent, name, limit)
		if err == nil {
			bundle[name] = data
		}
		return err
	}
	if err := read("checksums.txt", 64<<10); err != nil {
		return RustPreparation{}, err
	}
	if err := read("checksums.txt.sig", 4<<10); err != nil {
		return RustPreparation{}, err
	}
	checksums := bundle["checksums.txt"]
	if err := verify(checksums, bundle["checksums.txt.sig"]); err != nil {
		return RustPreparation{}, err
	}
	if err := read(rustChannel+".json", 4<<10); err != nil {
		return RustPreparation{}, err
	}
	channel := bundle[rustChannel+".json"]
	if err := verifySHA256(checksums, rustChannel+".json", channel); err != nil {
		return RustPreparation{}, err
	}
	var identity map[string]string
	if err := json.Unmarshal(channel, &identity); err != nil {
		return RustPreparation{}, fmt.Errorf("invalid signed Rust channel: %w", err)
	}
	version, source := identity["version"], identity["source"]
	baseVersion, _, _ := strings.Cut(version, "-")
	if len(identity) != 3 || identity["channel"] != rustChannel || !rustVersion.MatchString(version) ||
		ValidateReleaseVersion(baseVersion) != nil || !rustSource.MatchString(source) {
		return RustPreparation{}, errors.New("invalid signed Rust channel identity")
	}

	archivePrefix := "swarm-rust_" + version + "_"
	archive := archivePrefix + "darwin_all.tar.gz"
	sums, err := rustAssetChecksums(checksums, []string{
		rustChannel + ".json", rustInstaller, rustInstructions, archive,
		archivePrefix + "linux_arm64.tar.gz", archivePrefix + "linux_amd64.tar.gz",
	})
	if err != nil {
		return RustPreparation{}, err
	}
	for _, name := range []string{rustInstaller, rustInstructions, archive} {
		limit := int64(rustMetaLimit)
		if name == archive {
			limit = maxAssetBytes
		}
		if err := read(name, limit); err != nil {
			return RustPreparation{}, err
		}
		if err := verifySHA256(checksums, name, bundle[name]); err != nil {
			return RustPreparation{}, err
		}
	}
	var members map[string]string
	if err := inspectRustArchive(bundle[archive], version, source, &members); err != nil {
		return RustPreparation{}, err
	}
	members[rustInstaller], members[rustInstructions] = sums[rustInstaller], sums[rustInstructions]
	result := RustPreparation{
		Outcome: "verified", Channel: rustChannel, Version: version, Source: source,
		Archive: archive, SHA256: sums[archive], members: members,
		checksums: checksums, signature: bundle["checksums.txt.sig"],
	}
	if stage != "" {
		staged, err := writeRustStage(stage, bundle)
		if err != nil {
			return RustPreparation{}, err
		}
		result.Outcome, result.StageDir = "staged", staged
	}
	return result, nil
}

func readRustAsset(dir *os.File, name string, limit int64) ([]byte, error) {
	fd, err := unix.Openat(int(dir.Fd()), name, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if err != nil {
		return nil, fmt.Errorf("open Rust release asset %s: %w", name, err)
	}
	file := os.NewFile(uintptr(fd), name)
	defer func() { _ = file.Close() }()
	info, err := file.Stat()
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() || info.Size() > limit {
		return nil, fmt.Errorf("release asset %s must be a regular file of at most %d bytes", name, limit)
	}
	data, err := io.ReadAll(io.LimitReader(file, limit+1))
	if err == nil && int64(len(data)) > limit {
		return nil, fmt.Errorf("release asset %s exceeds %d bytes", name, limit)
	}
	return data, err
}

func rustAssetChecksums(data []byte, expected []string) (map[string]string, error) {
	sums := make(map[string]string)
	for line := range strings.SplitSeq(strings.TrimSuffix(string(data), "\n"), "\n") {
		fields := rustChecksumLine.FindStringSubmatch(line)
		if fields == nil || sums[fields[2]] != "" {
			return nil, errors.New("invalid or duplicate Rust release checksum entry")
		}
		sums[fields[2]] = fields[1]
	}
	if len(sums) != len(expected) {
		return nil, errors.New("signed checksums do not describe one complete Rust release")
	}
	for _, name := range expected {
		if sums[name] == "" {
			return nil, fmt.Errorf("signed Rust release is missing %s", name)
		}
	}
	return sums, nil
}

func inspectRustArchive(data []byte, version, source string, members *map[string]string) error {
	gz, err := gzip.NewReader(bytes.NewReader(data))
	if err != nil {
		return err
	}
	defer func() { _ = gz.Close() }()
	limited := &io.LimitedReader{R: gz, N: rustContentLimit + (32 << 20)}
	tr := tar.NewReader(limited)
	sums := make(map[string]string)
	meta := make(map[string][]byte, 2)
	var size int64
	for {
		member, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return err
		}
		name := member.Name
		if name == "." || name == ".." || !filepath.IsLocal(name) || path.Clean(name) != name ||
			strings.Contains(name, "\\") || member.Typeflag != tar.TypeReg || sums[name] != "" ||
			len(sums) >= 16384 || member.Size < 0 || member.Size > rustContentLimit-size {
			return fmt.Errorf("invalid Rust archive member %q", name)
		}
		size += member.Size

		hash := sha256.New()
		switch name {
		case "files.json", "compat.json":
			if member.Size > rustMetaLimit {
				return fmt.Errorf("archive metadata %s exceeds the size limit", name)
			}
			raw, err := io.ReadAll(io.TeeReader(tr, hash))
			if err != nil {
				return err
			}
			meta[name] = raw
		default:
			if _, err := io.Copy(hash, tr); err != nil {
				return err
			}
		}
		sums[name] = fmt.Sprintf("%x", hash.Sum(nil))
	}
	if _, err := io.Copy(io.Discard, limited); err != nil {
		return err
	}
	if limited.N == 0 {
		return errors.New("the Rust archive exceeds the expanded size limit")
	}
	delete(sums, "files.json")
	var manifest map[string]string
	if err := json.Unmarshal(meta["files.json"], &manifest); err != nil || len(manifest) != len(sums) {
		return errors.New("invalid Rust archive file manifest")
	}
	for name, digest := range sums {
		if manifest[name] != digest {
			return fmt.Errorf("the Rust archive member digest differs for %s", name)
		}
	}
	for _, name := range []string{"swarm", "LICENSE", "compat.json", "media-pins.json"} {
		if sums[name] == "" {
			return fmt.Errorf("the Rust archive is missing %s", name)
		}
	}
	var card struct {
		Format        int    `json:"format"`
		Channel       string `json:"channel"`
		Version       string `json:"version"`
		Source        string `json:"source"`
		ManagedFormat int    `json:"managed_format"`
		Runtime       int    `json:"upgrade_runtime"`
		StateABI      uint   `json:"state_abi"`
		MediaPins     string `json:"media_pins_sha256"`
	}
	if err := json.Unmarshal(meta["compat.json"], &card); err != nil {
		return fmt.Errorf("invalid Rust archive compatibility card: %w", err)
	}
	if card.Format != 1 || card.Channel != rustChannel || card.Version != version || card.Source != source ||
		card.ManagedFormat != 1 || card.Runtime != 2 || card.StateABI == 0 || card.MediaPins != sums["media-pins.json"] {
		return errors.New("the Rust archive compatibility differs from the signed native channel")
	}
	*members = sums
	return nil
}

func writeRustStage(dest string, bundle map[string][]byte) (string, error) {
	dest, err := filepath.Abs(dest)
	if err != nil {
		return "", err
	}
	parentPath, err := filepath.EvalSymlinks(filepath.Dir(dest))
	if err != nil {
		return "", err
	}
	parent, err := os.OpenRoot(parentPath)
	if err != nil {
		return "", err
	}
	defer func() { _ = parent.Close() }()
	dir, err := parent.Open(".")
	if err != nil {
		return "", err
	}
	defer func() { _ = dir.Close() }()
	parentInfo, err := dir.Stat()
	if err != nil {
		return "", err
	}
	if parentInfo.Sys().(*syscall.Stat_t).Uid != uint32(os.Geteuid()) || parentInfo.Mode().Perm()&0o077 != 0 {
		return "", errors.New("the Rust staging parent must be a private directory owned by the current user")
	}

	temp := ".rust-stage-" + rand.Text()
	if err := parent.Mkdir(temp, 0o700); err != nil {
		return "", err
	}
	defer func() { _ = parent.RemoveAll(temp) }()
	for name, data := range bundle {
		file, err := parent.OpenFile(filepath.Join(temp, name), os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
		if err != nil {
			return "", err
		}
		_, writeErr := file.Write(data)
		syncErr := file.Sync()
		closeErr := file.Close()
		for _, err := range []error{writeErr, syncErr, closeErr} {
			if err != nil {
				return "", err
			}
		}
	}
	staged, err := parent.Open(temp)
	if err != nil {
		return "", err
	}
	stagedInfo, statErr := staged.Stat()
	syncErr := staged.Sync()
	_ = staged.Close()
	if err := errors.Join(statErr, syncErr); err != nil {
		return "", err
	}

	fd := int(dir.Fd())
	name := filepath.Base(dest)
	published := filepath.Join(parentPath, name)
	if err := unix.RenameatxNp(fd, temp, fd, name, unix.RENAME_EXCL); err != nil {
		return "", fmt.Errorf("publish Rust stage at %s: %w", published, err)
	}
	if err := dir.Sync(); err != nil {
		return "", fmt.Errorf("the Rust stage was published at %s, but syncing its parent failed: %w", published, err)
	}
	if !sameRustStagePath(published, parentInfo, stagedInfo) {
		return "", fmt.Errorf("the Rust stage was published, but %s no longer resolves to the verified directory", published)
	}
	return published, nil
}

func sameRustStagePath(published string, parent, staged os.FileInfo) bool {
	visibleParent, err := os.Stat(filepath.Dir(published))
	if err != nil || !os.SameFile(parent, visibleParent) {
		return false
	}
	visibleStage, err := os.Lstat(published)
	return err == nil && os.SameFile(staged, visibleStage)
}
