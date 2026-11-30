package tui

import "testing"

// The editor has no Discord field; saving a job keeps the one set by spec file.
func TestScheduleEditorKeepsDiscordChannel(t *testing.T) {
	spec := blankSchedule(t.TempDir()).spec()
	spec.DiscordChannel = "1574743806006268047"
	if got := newScheduleDraft(spec).spec().DiscordChannel; got != spec.DiscordChannel {
		t.Fatalf("editor dropped the Discord channel: %q", got)
	}
}
