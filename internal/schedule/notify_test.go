package schedule

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"testing"
	"time"
)

func TestDiscordChannelIsOptionalAndValidated(t *testing.T) {
	store, spec, now := makeStore(t)
	for _, bad := range []string{"general", "0", "-1", "012", "1574743806006268047/1"} {
		spec.DiscordChannel = bad
		if _, err := PrepareJob(spec); err == nil {
			t.Errorf("accepted discord channel %q", bad)
		}
	}
	spec.DiscordChannel = "1574743806006268047"
	job, err := store.CreateJob(spec, now)
	if err != nil || job.Spec.DiscordChannel != spec.DiscordChannel {
		t.Fatalf("job %+v: %v", job.Spec, err)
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
	o.Spec.DiscordChannel = "1574743806006268047"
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
