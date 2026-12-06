package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestMigrationGuide(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := dispatch([]string{"migration-guide"}, &stdout, &stderr); code != 0 || stderr.Len() != 0 {
		t.Fatalf("migration-guide exited %d with stderr %q", code, &stderr)
	}
	for _, want := range []string{
		"legacy Go", "blob/v0.29.32/docs/operations/go-to-rust-migration.md",
		"releases/tag/rust/v1.0.4", "swarm ls --json", "--app-server --dry-run",
	} {
		if !strings.Contains(stdout.String(), want) {
			t.Errorf("migration-guide omitted %q", want)
		}
	}
	stdout.Reset()
	if code := dispatch([]string{"migration-guide", "--apply"}, &stdout, &stderr); code != misuseExit || stdout.Len() != 0 {
		t.Fatalf("unexpected migration-guide arguments exited %d with stdout %q", code, &stdout)
	}
}
