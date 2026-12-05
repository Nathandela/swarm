package upgrade

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/ed25519"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

const (
	testRustChannel = rustChannel + ".json"
	testRustArchive = "swarm-rust_0.1.0_darwin_all.tar.gz"
)

var testRustSource = strings.Repeat("a", 40)

func fixtureRustVerifier(pub ed25519.PublicKey) func([]byte, []byte) error {
	return func(data, sig []byte) error {
		raw, err := base64.StdEncoding.DecodeString(strings.TrimSpace(string(sig)))
		if err == nil && ed25519.Verify(pub, data, raw) {
			return nil
		}
		return errors.New("fixture signature rejected")
	}
}

func writeFixtureRustRelease(t *testing.T, archiveSource string) (string, func([]byte, []byte) error) {
	t.Helper()
	dist, verifier, _ := fixtureRustRelease(t, archiveSource, []byte("fixture binary"))
	return dist, verifier
}

func fixtureRustRelease(t *testing.T, archiveSource string, binary []byte) (string, func([]byte, []byte) error, ed25519.PublicKey) {
	t.Helper()
	var compressed bytes.Buffer
	gzipWriter := gzip.NewWriter(&compressed)
	tarWriter := tar.NewWriter(gzipWriter)
	members := map[string][]byte{
		"swarm": binary, "LICENSE": []byte("fixture license"), "media-pins.json": []byte("{}"),
	}
	members["compat.json"] = fmt.Appendf(nil, `{"format":1,"managed_format":1,"upgrade_runtime":2,"state_abi":1,"channel":%q,"version":"0.1.0","source":%q,"media_pins_sha256":"%x"}`,
		rustChannel, archiveSource, sha256.Sum256(members["media-pins.json"]))
	sums := make(map[string]string)
	for name, data := range members {
		sums[name] = fmt.Sprintf("%x", sha256.Sum256(data))
	}
	var err error
	members["files.json"], err = json.Marshal(sums)
	if err != nil {
		t.Fatal(err)
	}
	for name, data := range members {
		if err := tarWriter.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(data))}); err != nil {
			t.Fatal(err)
		}
		if _, err := tarWriter.Write(data); err != nil {
			t.Fatal(err)
		}
	}
	if err := tarWriter.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gzipWriter.Close(); err != nil {
		t.Fatal(err)
	}
	artifacts := map[string][]byte{
		testRustChannel:  fmt.Appendf(nil, `{"channel":%q,"version":"0.1.0","source":%q}`, rustChannel, testRustSource),
		testRustArchive:  compressed.Bytes(),
		rustInstructions: []byte("fixture instructions"),
		rustInstaller:    []byte("raise RuntimeError('preparation must never execute this file')"),
	}
	var checksums []byte
	for name, data := range artifacts {
		checksums = fmt.Appendf(checksums, "%x  %s\n", sha256.Sum256(data), name)
	}
	for _, name := range []string{"swarm-rust_0.1.0_linux_amd64.tar.gz", "swarm-rust_0.1.0_linux_arm64.tar.gz"} {
		checksums = fmt.Appendf(checksums, "%064x  %s\n", 0, name)
	}
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	artifacts["checksums.txt"] = checksums
	artifacts["checksums.txt.sig"] = []byte(base64.StdEncoding.EncodeToString(ed25519.Sign(priv, checksums)))
	dist := t.TempDir()
	for name, data := range artifacts {
		if err := os.WriteFile(filepath.Join(dist, name), data, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	return dist, fixtureRustVerifier(pub), pub
}

func TestPrepareRustDryRunAndStage(t *testing.T) {
	dist, verify := writeFixtureRustRelease(t, testRustSource)

	got, err := prepareRust(dist, "", verify)
	if err != nil || got.Outcome != "verified" || got.Archive != testRustArchive ||
		got.Version != "0.1.0" || got.Source != testRustSource || len(got.SHA256) != 64 || got.StageDir != "" {
		t.Fatalf("dry run = %+v, %v", got, err)
	}
	if _, err := PrepareRust(dist, ""); err == nil || !strings.Contains(err.Error(), "no trusted release key") {
		t.Fatalf("production verifier accepted fixture key: %v", err)
	}

	stage := filepath.Join(privateRustStageParent(t), "verified")
	got, err = prepareRust(dist, stage, verify)
	if err != nil || got.Outcome != "staged" {
		t.Fatalf("stage = %+v, %v", got, err)
	}
	published, err := filepath.EvalSymlinks(stage)
	if err != nil || got.StageDir != published {
		t.Fatalf("published path = %q, report = %q, error = %v", published, got.StageDir, err)
	}
	entries, err := os.ReadDir(stage)
	if err != nil || len(entries) != 6 {
		t.Fatalf("staged entries = %v, error = %v", entries, err)
	}
	for _, entry := range entries {
		name := entry.Name()
		info, err := entry.Info()
		if err != nil || !info.Mode().IsRegular() || info.Mode().Perm() != 0o600 {
			t.Fatalf("stage mode for %s = %v, %v", name, info, err)
		}
		data, err := os.ReadFile(filepath.Join(stage, name))
		if err != nil {
			t.Fatal(err)
		}
		original, err := os.ReadFile(filepath.Join(dist, name))
		if err != nil || !bytes.Equal(data, original) {
			t.Fatalf("staged bytes differ for %s, error = %v", name, err)
		}
	}
	if _, err := prepareRust(dist, stage, verify); !errors.Is(err, os.ErrExist) {
		t.Fatalf("collision error = %v", err)
	}
	entries, err = os.ReadDir(filepath.Dir(stage))
	if err != nil || len(entries) != 1 || entries[0].Name() != "verified" {
		t.Fatalf("stage parent entries after collision = %v, error = %v", entries, err)
	}
}

func TestPrepareRustRefusesBeforePublishing(t *testing.T) {
	for _, test := range []struct {
		name, archiveSource, change, want string
	}{
		{"different signed source in archive", strings.Repeat("b", 40), "", "compatibility differs"},
		{"modified signed installer", testRustSource, "overwrite", "hashes to"},
		{"symlink to valid signed installer", testRustSource, "symlink", "open Rust release asset"},
		{"group accessible output parent", testRustSource, "parent", "private directory"},
	} {
		t.Run(test.name, func(t *testing.T) {
			dist, verify := writeFixtureRustRelease(t, test.archiveSource)
			installer := filepath.Join(dist, rustInstaller)
			parent := privateRustStageParent(t)
			switch test.change {
			case "overwrite":
				if err := os.WriteFile(installer, []byte("untrusted installer"), 0o600); err != nil {
					t.Fatal(err)
				}
			case "symlink":
				target := filepath.Join(dist, "alias")
				if err := os.Rename(installer, target); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(target, installer); err != nil {
					t.Fatal(err)
				}
			case "parent":
				if err := os.Chmod(parent, 0o750); err != nil {
					t.Fatal(err)
				}
			}
			_, err := prepareRust(dist, filepath.Join(parent, "stage"), verify)
			if err == nil || !strings.Contains(err.Error(), test.want) {
				t.Fatalf("got %v, want %q", err, test.want)
			}
			entries, err := os.ReadDir(parent)
			if err != nil || len(entries) != 0 {
				t.Fatalf("unsafe stage left files: %v, %v", entries, err)
			}
		})
	}
}

func TestPrepareRustDisposableNativeRelease(t *testing.T) {
	dist, pubPath := os.Getenv("SWARM_TEST_RUST_DIST"), os.Getenv("SWARM_TEST_RUST_PUBLIC_KEY")
	if dist == "" || pubPath == "" {
		t.Skip("set SWARM_TEST_RUST_DIST and SWARM_TEST_RUST_PUBLIC_KEY to exercise a signed native distribution")
	}
	contents, err := os.ReadFile(pubPath)
	if err != nil {
		t.Fatal(err)
	}
	block, _ := pem.Decode(contents)
	if block == nil {
		t.Fatal("expected a PEM public key")
	}
	key, err := x509.ParsePKIXPublicKey(block.Bytes)
	pub, ok := key.(ed25519.PublicKey)
	if err != nil || !ok {
		t.Fatalf("expected an Ed25519 public key: %v", err)
	}

	stage := os.Getenv("SWARM_TEST_RUST_STAGE_DIR")
	if stage == "" {
		stage = filepath.Join(privateRustStageParent(t), "staged")
	}
	prepared, err := prepareRust(dist, stage, fixtureRustVerifier(pub))
	if err != nil {
		t.Fatal(err)
	}
	expected := []string{"checksums.txt", "checksums.txt.sig", testRustChannel, rustInstaller, rustInstructions, prepared.Archive}
	entries, err := os.ReadDir(prepared.StageDir)
	if err != nil || len(entries) != len(expected) {
		t.Fatalf("staged entries = %v, error = %v", entries, err)
	}
	for _, entry := range entries {
		if !slices.Contains(expected, entry.Name()) {
			t.Fatalf("unexpected staged file %s", entry.Name())
		}
	}
	t.Logf("staged %s %s sha256 %s", prepared.Version, prepared.Source, prepared.SHA256)
}

func privateRustStageParent(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	if err := os.Chmod(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestPrepareRustDetectsReplacedStagePath(t *testing.T) {
	parent := filepath.Join(t.TempDir(), "parent")
	staged := filepath.Join(parent, "stage")
	if err := os.MkdirAll(staged, 0o700); err != nil {
		t.Fatal(err)
	}
	parentInfo, err := os.Stat(parent)
	if err != nil {
		t.Fatal(err)
	}
	stagedInfo, err := os.Stat(staged)
	if err != nil {
		t.Fatal(err)
	}
	if !sameRustStagePath(staged, parentInfo, stagedInfo) {
		t.Fatal("an unchanged path failed identity verification")
	}
	if err := os.Rename(staged, staged+"-original"); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(staged+"-original", staged); err != nil {
		t.Fatal(err)
	}
	if sameRustStagePath(staged, parentInfo, stagedInfo) {
		t.Fatal("accepted a replacement symlink")
	}
	if err := os.Remove(staged); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(staged+"-original", staged); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(parent, parent+"-original"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(parent, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(filepath.Join(parent+"-original", "stage"), staged); err != nil {
		t.Fatal(err)
	}
	if sameRustStagePath(staged, parentInfo, stagedInfo) {
		t.Fatal("accepted a replacement parent")
	}
}
