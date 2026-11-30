package schedule

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	bolt "go.etcd.io/bbolt"
)

func TestDiscordNoticeTargetIsOptionalAndValidated(t *testing.T) {
	store, spec, now := makeStore(t)
	const install = "0c468a8da9d20ec67ed10cc57dfa8cfc"
	for _, bad := range [][2]string{
		{install, "general"}, {install, "0"}, {install, "-1"}, {install, "012"}, {install, "1574743806006268047/1"},
		{"", "1574743806006268047"}, {install, ""}, {"has space", "1574743806006268047"}, {strings.Repeat("a", 129), "1574743806006268047"},
	} {
		spec.DiscordInstallation, spec.DiscordChannel = bad[0], bad[1]
		if _, err := PrepareJob(spec); err == nil {
			t.Errorf("accepted Discord target %q", bad)
		}
	}
	spec.DiscordInstallation, spec.DiscordChannel = install, "1574743806006268047"
	job, err := store.CreateJob(spec, now)
	if err != nil || job.Spec.DiscordChannel != spec.DiscordChannel || job.Spec.DiscordInstallation != install {
		t.Fatalf("job %+v: %v", job.Spec, err)
	}
}

// The notifier reads outcomes without creating or writing the catalog, and
// only returns runs whose outcome is recent.
func TestRecentOutcomesIsReadOnlyAndBounded(t *testing.T) {
	dir := t.TempDir()
	if _, err := OpenExisting(dir); err == nil {
		t.Fatal("opened a catalog that does not exist")
	}
	if _, err := os.Stat(filepath.Join(dir, "schedules")); !os.IsNotExist(err) {
		t.Fatalf("read-only open created the catalog: %v", err)
	}
	store, err := Open(dir)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 11, 30, 8, 0, 0, 0, time.UTC)
	old := Occurrence{ID: "old", JobID: "j", State: OccurrenceReady, DueAt: now.Add(-72 * time.Hour), CompletedAt: now.Add(-71 * time.Hour)}
	late := Occurrence{ID: "late", JobID: "j", State: OccurrenceReady, DueAt: now.Add(-72 * time.Hour), CompletedAt: now.Add(-time.Hour)}
	blocked := Occurrence{ID: "blocked", JobID: "j", State: OccurrenceBlocked, DueAt: now.Add(-2 * time.Hour)}
	if err = store.update(func(tx *bolt.Tx) error {
		for _, o := range []Occurrence{old, late, blocked} {
			if err := putRecord(tx, runsBucket, o.ID, o); err != nil {
				return err
			}
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	reader, err := OpenExisting(dir)
	if err != nil {
		t.Fatal(err)
	}
	runs, err := reader.RecentOutcomes(now.Add(-24 * time.Hour))
	if err != nil {
		t.Fatal(err)
	}
	var ids []string
	for _, o := range runs {
		ids = append(ids, o.ID)
	}
	if strings.Join(ids, ",") != "blocked,late" { // oldest outcome first
		t.Fatalf("recent outcomes %v", ids)
	}
	if got := late.OutcomeAt(); !got.Equal(late.CompletedAt) {
		t.Fatalf("outcome time %v", got)
	}
}

// Jobs saved before this field existed keep their request hash.
func TestUnsetDiscordChannelLeavesRequestHashUnchanged(t *testing.T) {
	_, spec, now := makeStore(t)
	o := Occurrence{ID: "x", JobID: "j", RevisionID: "r", Spec: spec, DueAt: now, ClaimedAt: now}
	hash, err := requestHash(o)
	if err != nil {
		t.Fatal(err)
	}
	legacy := legacyRequestHash(t, o)
	if hash != legacy {
		t.Fatalf("hash changed for a job without a Discord channel: %s != %s", hash, legacy)
	}
	o.Spec.DiscordInstallation, o.Spec.DiscordChannel = "install", "1574743806006268047"
	if changed, _ := requestHash(o); changed == hash {
		t.Fatal("the Discord channel is not part of the dispatch inputs")
	}
}

// legacyRequestHash is requestHash as computed by releases without DiscordChannel.
func legacyRequestHash(t *testing.T, o Occurrence) string {
	t.Helper()
	type legacySpec struct {
		Name         string        `json:"name"`
		Prompt       string        `json:"prompt"`
		Directory    string        `json:"directory"`
		Authority    string        `json:"authority"`
		Workspace    string        `json:"workspace"`
		Agents       []string      `json:"agents"`
		Calendar     Calendar      `json:"calendar"`
		Grace        time.Duration `json:"grace"`
		AllowOverlap bool          `json:"allow_overlap"`
	}
	s := o.Spec
	data, err := json.Marshal(struct {
		ID, JobID, RevisionID string
		Spec                  legacySpec
		DueAt, ClaimedAt      time.Time
		Manual                bool
	}{o.ID, o.JobID, o.RevisionID, legacySpec{s.Name, s.Prompt, s.Directory, s.Authority, s.Workspace, s.Agents, s.Calendar, s.Grace, s.AllowOverlap}, o.DueAt, o.ClaimedAt, o.Manual})
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}
