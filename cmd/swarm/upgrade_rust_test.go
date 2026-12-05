package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestUpgradePrepareRustRejectsIncompatibleFlags(t *testing.T) {
	for _, args := range [][]string{
		{"--prepare-rust", "--dist", "local"},
		{"--prepare-rust", "--dry-run"},
		{"--prepare-rust", "--dist", "local", "--dry-run", "--stage-dir", "new"},
		{"--prepare-rust", "--dist", "local", "--dry-run", "--unattended"},
		{"--prepare-rust", "--dist", "local", "--stage-dir", "new", "--activate"},
		{"--prepare-rust", "--dist", "local", "--stage-dir", "new", "--rollback"},
		{"--dist", "local", "--dry-run"},
		{"--dist=", "--unattended"},
		{"--prepare-rust", "--dist", "local", "--dry-run", "extra"},
	} {
		var stdout, stderr bytes.Buffer
		if code := runUpgrade(args, &stdout, &stderr); code != 2 || !strings.Contains(stderr.String(), "usage: swarm upgrade --prepare-rust") {
			t.Errorf("runUpgrade(%v) exit %d, stdout = %q, stderr = %q", args, code, stdout.String(), stderr.String())
		}
	}
}
