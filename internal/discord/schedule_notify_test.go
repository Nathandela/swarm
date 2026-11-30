package discord

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/schedule"
	"github.com/bwmarrin/discordgo"
)

const notifyChannel = "555"

func notifyRun(state schedule.OccurrenceState) schedule.Occurrence {
	o := schedule.Occurrence{
		ID: strings.Repeat("ab", 32), JobID: "01M86KV9PZ7N79KBJ9XQRBGWY3", State: state,
		DueAt: time.Date(2026, 11, 30, 0, 0, 0, 0, time.UTC),
		Spec:  schedule.JobSpec{Name: "fii-nightly-refacto", DiscordChannel: notifyChannel},
	}
	if state == schedule.OccurrenceReady {
		o.Completion = &schedule.Completion{Summary: "Opened one refactor PR. @everyone <@77> see it.",
			Links: []string{"https://github.com/Quanthome/fii/pull/3907", "file:///etc/passwd", "javascript:alert(1)"}}
	} else {
		o.Detail = "overlap with active occurrence e6590ef7"
	}
	return o
}

func TestScheduleNoticeBody(t *testing.T) {
	body, ok := scheduleNoticeBody(notifyRun(schedule.OccurrenceReady))
	if !ok {
		t.Fatal("ready run with a channel has no notice")
	}
	for _, want := range []string{"fii-nightly-refacto", "finished", "Opened one refactor PR.", "https://github.com/Quanthome/fii/pull/3907", "Run abababababab", "2026-11-30 00:00 UTC"} {
		if !strings.Contains(body, want) {
			t.Errorf("body lacks %q:\n%s", want, body)
		}
	}
	for _, banned := range []string{"file://", "javascript:"} {
		if strings.Contains(body, banned) {
			t.Errorf("body relays non-web link %q", banned)
		}
	}
	for _, state := range []schedule.OccurrenceState{schedule.OccurrenceBlocked, schedule.OccurrenceIncomplete, schedule.OccurrenceExhausted, schedule.OccurrenceMissed, schedule.OccurrenceAttention} {
		body, ok := scheduleNoticeBody(notifyRun(state))
		if !ok || !strings.Contains(body, "did not finish: "+string(state)) || !strings.Contains(body, "overlap with active occurrence") {
			t.Errorf("%s: %v %q", state, ok, body)
		}
	}
	for _, state := range []schedule.OccurrenceState{schedule.OccurrenceQueued, schedule.OccurrenceWorking, schedule.OccurrenceNeedsInput} {
		if _, ok := scheduleNoticeBody(notifyRun(state)); ok {
			t.Errorf("%s run is not terminal", state)
		}
	}
	waiting := notifyRun(schedule.OccurrenceBlocked)
	waiting.Spec.AllowOverlap = true
	waiting.Attempts = []schedule.Attempt{{State: schedule.AttemptDeferred}}
	if _, ok := scheduleNoticeBody(waiting); ok {
		t.Error("a blocked run waiting to retry was notified")
	}
	unset := notifyRun(schedule.OccurrenceReady)
	unset.Spec.DiscordChannel = ""
	if _, ok := scheduleNoticeBody(unset); ok {
		t.Error("a job without a channel was notified")
	}
	long := notifyRun(schedule.OccurrenceReady)
	long.Completion.Summary = strings.Repeat("x", 10000)
	if body, _ := scheduleNoticeBody(long); len([]rune(body)) > 2000 {
		t.Errorf("body exceeds Discord's limit: %d", len([]rune(body)))
	}
}

// fakeNotifyDiscord records posts and serves channel history.
type fakeNotifyDiscord struct {
	mu       sync.Mutex
	posts    []map[string]any
	history  []discordgo.Message
	fail     int  // fail the next N posts with 500
	land     bool // a failed post still lands in history
	channel  string
	statuses []int
}

func (f *fakeNotifyDiscord) handler(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	switch {
	case r.URL.Path == "/channels/"+notifyChannel && r.Method == http.MethodGet:
		_, _ = fmt.Fprint(w, f.channel)
	case r.URL.Path == "/channels/"+notifyChannel+"/messages" && r.Method == http.MethodGet:
		_ = json.NewEncoder(w).Encode(append([]discordgo.Message{}, f.history...))
	case r.URL.Path == "/channels/"+notifyChannel+"/messages" && r.Method == http.MethodPost:
		var body map[string]any
		_ = json.NewDecoder(r.Body).Decode(&body)
		f.posts = append(f.posts, body)
		msg := discordgo.Message{ID: fmt.Sprint(9000 + len(f.posts)), ChannelID: notifyChannel, GuildID: "10",
			Content: body["content"].(string), Author: &discordgo.User{ID: "99"}}
		if f.fail > 0 {
			f.fail--
			if f.land {
				f.history = append(f.history, msg)
			}
			w.WriteHeader(500)
			return
		}
		f.history = append(f.history, msg)
		_ = json.NewEncoder(w).Encode(msg)
	default:
		w.WriteHeader(404)
	}
}

func notifyConnector(t *testing.T, f *fakeNotifyDiscord) *teammateConnector {
	if f.channel == "" {
		f.channel = `{"id":"555","guild_id":"10","type":0}`
	}
	c, _ := teammateTestConnector(t, f.handler)
	return c
}

func TestScheduleNoticePostsOnceWithoutMentions(t *testing.T) {
	f := &fakeNotifyDiscord{}
	c := notifyConnector(t, f)
	runs := []schedule.Occurrence{notifyRun(schedule.OccurrenceReady), notifyRun(schedule.OccurrenceWorking)}
	for range 3 {
		c.notifyScheduleRuns(context.Background(), runs)
	}
	if len(f.posts) != 1 {
		t.Fatalf("%d posts", len(f.posts))
	}
	post := f.posts[0]
	mentions, _ := post["allowed_mentions"].(map[string]any)
	if parse, _ := mentions["parse"].([]any); mentions == nil || len(parse) != 0 || mentions["users"] != nil {
		t.Errorf("allowed_mentions %v", post["allowed_mentions"])
	}
	if nonce, _ := post["nonce"].(string); nonce == "" || len(nonce) > 25 || post["enforce_nonce"] != true {
		t.Errorf("nonce %v enforce %v", post["nonce"], post["enforce_nonce"])
	}
}

// A restarted connector reads the same store and does not post again.
func TestScheduleNoticeSurvivesRestart(t *testing.T) {
	f := &fakeNotifyDiscord{}
	c := notifyConnector(t, f)
	run := notifyRun(schedule.OccurrenceBlocked)
	c.notifyScheduleRuns(context.Background(), []schedule.Occurrence{run})
	restarted := &teammateConnector{service: c.service, client: c.client, manager: c.manager, wake: make(chan struct{}, 1)}
	restarted.notifyScheduleRuns(context.Background(), []schedule.Occurrence{run})
	if len(f.posts) != 1 {
		t.Fatalf("%d posts", len(f.posts))
	}
	// A later state of the same run is a separate notice.
	run.State = schedule.OccurrenceReady
	run.Completion = &schedule.Completion{Summary: "done"}
	restarted.notifyScheduleRuns(context.Background(), []schedule.Occurrence{run})
	if len(f.posts) != 2 {
		t.Fatalf("%d posts after state change", len(f.posts))
	}
}

// A post whose response was lost but which reached Discord is found in history.
func TestAmbiguousPostThatLandedIsNotRepeated(t *testing.T) {
	f := &fakeNotifyDiscord{fail: 1, land: true}
	c := notifyConnector(t, f)
	run := []schedule.Occurrence{notifyRun(schedule.OccurrenceReady)}
	c.notifyScheduleRuns(context.Background(), run)
	c.service.Now = func() time.Time { return time.Now().Add(2 * time.Minute) }
	c.notifyScheduleRuns(context.Background(), run)
	c.notifyScheduleRuns(context.Background(), run)
	if len(f.posts) != 1 || len(f.history) != 1 {
		t.Fatalf("%d posts, %d messages", len(f.posts), len(f.history))
	}
	n, err := c.service.Store.scheduleNotice(scheduleNoticeKey(c.service.Config.InstallationID, run[0]))
	if err != nil || n.MessageID != "9001" {
		t.Fatalf("notice %+v: %v", n, err)
	}
}

// A failed post that never reached Discord is retried with the same nonce.
func TestFailedPostIsRetried(t *testing.T) {
	f := &fakeNotifyDiscord{fail: 1}
	c := notifyConnector(t, f)
	run := []schedule.Occurrence{notifyRun(schedule.OccurrenceReady)}
	c.notifyScheduleRuns(context.Background(), run)
	c.service.Now = func() time.Time { return time.Now().Add(2 * time.Minute) }
	c.notifyScheduleRuns(context.Background(), run)
	if len(f.posts) != 2 || len(f.history) != 1 || f.posts[0]["nonce"] != f.posts[1]["nonce"] {
		t.Fatalf("%d posts, %d messages, nonces %v %v", len(f.posts), len(f.history), f.posts[0]["nonce"], f.posts[1]["nonce"])
	}
	c.notifyScheduleRuns(context.Background(), run)
	if len(f.posts) != 2 {
		t.Fatalf("%d posts after delivery", len(f.posts))
	}
}

// Undelivered notices stop after a day rather than posting stale news.
func TestUndeliveredNoticeIsAbandonedAfterADay(t *testing.T) {
	f := &fakeNotifyDiscord{fail: 100}
	c := notifyConnector(t, f)
	run := []schedule.Occurrence{notifyRun(schedule.OccurrenceReady)}
	c.notifyScheduleRuns(context.Background(), run)
	c.service.Now = func() time.Time { return time.Now().Add(25 * time.Hour) }
	c.notifyScheduleRuns(context.Background(), run)
	if len(f.posts) != 1 {
		t.Fatalf("%d posts", len(f.posts))
	}
}

// Targets are limited to text channels of the configured guilds; the target
// is never added to the channels the connector reads.
func TestScheduleNoticeTargetMustBeAGuildTextChannel(t *testing.T) {
	for _, channel := range []string{
		`{"id":"555","guild_id":"11","type":0}`,
		`{"id":"555","guild_id":"10","type":11,"parent_id":"20","thread_metadata":{}}`,
		`{"id":"555","type":1}`,
	} {
		f := &fakeNotifyDiscord{channel: channel}
		c := notifyConnector(t, f)
		c.notifyScheduleRuns(context.Background(), []schedule.Occurrence{notifyRun(schedule.OccurrenceReady)})
		if len(f.posts) != 0 {
			t.Errorf("posted to %s", channel)
		}
		if containsID(c.service.Config.ChannelIDs, notifyChannel) {
			t.Error("notice target widened ingress")
		}
	}
}
