package tui

import (
	"testing"

	"github.com/Nathandela/swarm/internal/schedule"
)

// The editor has no Discord fields; saving a job keeps the binding set by spec file.
func TestScheduleEditorKeepsDiscordBinding(t *testing.T) {
	spec := blankSchedule(t.TempDir()).spec()
	spec.Name, spec.Prompt = "nightly", "Run it."
	spec.DiscordInstallation, spec.DiscordChannel = "0c468a8da9d20ec67ed10cc57dfa8cfc", "1574743806006268047"
	got := newScheduleDraft(spec).spec()
	if got.DiscordInstallation != spec.DiscordInstallation || got.DiscordChannel != spec.DiscordChannel {
		t.Fatalf("editor changed the Discord binding: %q %q", got.DiscordInstallation, got.DiscordChannel)
	}
	if _, err := schedule.PrepareJob(got); err != nil {
		t.Fatalf("saved binding is invalid: %v", err)
	}
}
