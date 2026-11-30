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

const (
	notifyChannel = "555"
	notifyInstall = "install"
)

var notifyDue = time.Date(2026, 11, 30, 0, 0, 0, 0, time.UTC)

func notifyRun(state schedule.OccurrenceState) schedule.Occurrence {
	o := schedule.Occurrence{
		ID: strings.Repeat("ab", 32), JobID: "01M86KV9PZ7N79KBJ9XQRBGWY3", State: state, DueAt: notifyDue,
		Detail: "Workspace /home/ubuntu/.ssh/id_ed25519 token=hunter2 overlaps another session",
		Spec:   schedule.JobSpec{Name: "fii-nightly-refacto", DiscordInstallation: notifyInstall, DiscordChannel: notifyChannel},
	}
	if state == schedule.OccurrenceReady {
		o.CompletedAt = notifyDue.Add(20 * time.Minute)
		o.Completion = &schedule.Completion{Summary: "Opened one refactor PR. @everyone <@77> see it.",
			Links: []string{"https://github.com/Quanthome/fii/pull/3907", "file:///etc/passwd", "javascript:alert(1)"}}
	}
	return o
}

func TestScheduleNoticeBody(t *testing.T) {
	body, ok := scheduleNoticeBody(notifyRun(schedule.OccurrenceReady))
	if !ok {
		t.Fatal("ready run with a target has no notice")
	}
	for _, want := range []string{"**fii-nightly-refacto** finished.", "Opened one refactor PR.", "https://github.com/Quanthome/fii/pull/3907", "Run abababababab", "2026-11-30 00:00 UTC", "swarm schedule history 01M86KV9PZ7N79KBJ9XQRBGWY3"} {
		if !strings.Contains(body, want) {
			t.Errorf("body lacks %q:\n%s", want, body)
		}
	}
	for _, banned := range []string{"file://", "javascript:"} {
		if strings.Contains(body, banned) {
			t.Errorf("body relays non-web link %q", banned)
		}
	}
	for _, state := range []schedule.OccurrenceState{schedule.OccurrenceBlocked, schedule.OccurrenceIncomplete, schedule.OccurrenceExhausted, schedule.OccurrenceMissed} {
		body, ok := scheduleNoticeBody(notifyRun(state))
		if !ok || body != scheduleNoticeBodyFor(t, state) {
			t.Errorf("%s: %v %q", state, ok, body)
		}
		for _, secret := range []string{"/home/ubuntu", "id_ed25519", "hunter2", "overlaps"} {
			if strings.Contains(body, secret) {
				t.Errorf("%s notice relays scheduler detail %q", state, secret)
			}
		}
	}
	// Attention can still recover to Ready, so it is not an outcome.
	for _, state := range []schedule.OccurrenceState{schedule.OccurrenceQueued, schedule.OccurrenceWorking, schedule.OccurrenceNeedsInput, schedule.OccurrenceAttention} {
		if _, ok := scheduleNoticeBody(notifyRun(state)); ok {
			t.Errorf("%s run is not an outcome", state)
		}
	}
	waiting := notifyRun(schedule.OccurrenceBlocked)
	waiting.Spec.AllowOverlap = true
	waiting.Attempts = []schedule.Attempt{{State: schedule.AttemptDeferred}}
	if _, ok := scheduleNoticeBody(waiting); ok {
		t.Error("a blocked run waiting to retry was notified")
	}
	unset := notifyRun(schedule.OccurrenceReady)
	unset.Spec.DiscordChannel, unset.Spec.DiscordInstallation = "", ""
	if _, ok := scheduleNoticeBody(unset); ok {
		t.Error("a job without a target was notified")
	}
}

func scheduleNoticeBodyFor(t *testing.T, state schedule.OccurrenceState) string {
	t.Helper()
	text := map[schedule.OccurrenceState]string{
		schedule.OccurrenceBlocked:    "did not run: its workspace was in use by another run or session.",
		schedule.OccurrenceIncomplete: "did not finish: the worker stopped without recording a result.",
		schedule.OccurrenceExhausted:  "did not run: none of its agents could start.",
		schedule.OccurrenceMissed:     "did not run: its scheduled time passed while Swarm was not running.",
	}[state]
	return "Scheduled job **fii-nightly-refacto** " + text + "\nRun abababababab, due 2026-11-30 00:00 UTC. Details: swarm schedule history 01M86KV9PZ7N79KBJ9XQRBGWY3"
}

func TestScheduleNoticeFitsDiscordLimit(t *testing.T) {
	o := notifyRun(schedule.OccurrenceReady)
	o.Spec.Name = strings.Repeat("\U0001D11E", 300)
	o.Completion.Summary = strings.Repeat("\U0001F600x", 3000)
	o.Completion.Links = nil
	for i := range 6 {
		o.Completion.Links = append(o.Completion.Links, fmt.Sprintf("https://example.com/%d/%s", i, strings.Repeat("p", 170)))
	}
	body, ok := scheduleNoticeBody(o)
	footer := "\nRun abababababab, due 2026-11-30 00:00 UTC. Details: swarm schedule history 01M86KV9PZ7N79KBJ9XQRBGWY3"
	if !ok || lengthUTF16(body) > 2000 || !strings.HasSuffix(body, footer) {
		t.Fatalf("%d UTF-16 units, footer kept %v", lengthUTF16(body), strings.HasSuffix(body, footer))
	}
	if !strings.Contains(body, "https://example.com/4/") || strings.Contains(body, "https://example.com/5/") || !strings.Contains(body, "...") {
		t.Errorf("links or clipped summary missing:\n%s", body)
	}
	if strings.ContainsRune(body, '\uFFFD') {
		t.Error("clipping split a character")
	}
}

// fakeNotifyDiscord applies enforce_nonce: a repeated nonce returns the first message.
type fakeNotifyDiscord struct {
	mu        sync.Mutex
	posts     []map[string]any
	messages  []discordgo.Message
	byNonce   map[string]discordgo.Message
	lose      int // create the message but lose the response
	limited   int // answer 429 to this many requests
	reject    int // permanent rejection status
	channel   string
	histories int
	onTarget  func() // runs when the target channel is fetched
	targetErr int    // answer the target fetch with this status
}

func (f *fakeNotifyDiscord) handler(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	switch {
	case r.URL.Path == "/channels/"+notifyChannel && r.Method == http.MethodGet:
		if f.onTarget != nil {
			f.onTarget()
		}
		if f.targetErr != 0 {
			w.WriteHeader(f.targetErr)
			return
		}
		_, _ = fmt.Fprint(w, f.channel)
	case r.URL.Path == "/channels/"+notifyChannel+"/messages" && r.Method == http.MethodGet:
		f.histories++
		_, _ = fmt.Fprint(w, "[]")
	case r.URL.Path == "/channels/"+notifyChannel+"/messages" && r.Method == http.MethodPost:
		var body map[string]any
		_ = json.NewDecoder(r.Body).Decode(&body)
		f.posts = append(f.posts, body)
		if f.limited > 0 {
			f.limited--
			w.WriteHeader(429)
			_, _ = fmt.Fprint(w, `{"retry_after":0.001,"global":false}`)
			return
		}
		if f.reject != 0 {
			w.WriteHeader(f.reject)
			return
		}
		nonce, _ := body["nonce"].(string)
		msg, seen := f.byNonce[nonce]
		if !seen {
			msg = discordgo.Message{ID: fmt.Sprint(9001 + len(f.messages)), ChannelID: notifyChannel, GuildID: "10",
				Content: body["content"].(string), Author: &discordgo.User{ID: "99"}}
			f.messages = append(f.messages, msg)
			if f.byNonce == nil {
				f.byNonce = map[string]discordgo.Message{}
			}
			f.byNonce[nonce] = msg
		}
		if f.lose > 0 {
			f.lose--
			w.WriteHeader(502)
			return
		}
		_ = json.NewEncoder(w).Encode(msg)
	default:
		w.WriteHeader(404)
	}
}

type notifyHarness struct {
	t     *testing.T
	f     *fakeNotifyDiscord
	dir   string
	clock time.Time
	c     *teammateConnector
}

func newNotifyHarness(t *testing.T, f *fakeNotifyDiscord, install string) *notifyHarness {
	if f.channel == "" {
		f.channel = `{"id":"555","guild_id":"10","type":0}`
	}
	h := &notifyHarness{t: t, f: f, dir: t.TempDir(), clock: notifyDue.Add(time.Hour)}
	h.open(install)
	return h
}

// open starts a connector on the harness ledger, as a restarted process would.
func (h *notifyHarness) open(install string) {
	store, err := OpenStore(h.dir)
	if err != nil {
		h.t.Fatal(err)
	}
	h.t.Cleanup(func() { _ = store.Close() })
	client, err := NewDiscordClient("test")
	if err != nil {
		h.t.Fatal(err)
	}
	client.apiBase = mockEndpoints(h.t, h.f.handler)
	cfg := Config{Mode: "teammate", InstallationID: install, ApplicationID: "99", GuildIDs: []string{"10"}, ChannelIDs: []string{"20"}}
	svc := NewService(cfg, store, nil, ScopedMessenger{Client: client, Config: cfg})
	svc.SetBotID("99")
	svc.Now = func() time.Time { return h.clock }
	h.c = &teammateConnector{service: svc, client: client, wake: make(chan struct{}, 1)}
}

func (h *notifyHarness) restart(after time.Duration) {
	if err := h.c.service.Store.Close(); err != nil {
		h.t.Fatal(err)
	}
	h.clock = h.clock.Add(after)
	h.open(h.c.service.Config.InstallationID)
}

func (h *notifyHarness) pass(runs ...schedule.Occurrence) {
	h.c.notifyScheduleRuns(context.Background(), runs)
}

func (h *notifyHarness) issues() []ScheduleNoticeIssue {
	issues, err := h.c.service.Store.scheduleNoticeIssues(h.c.service.Config.InstallationID)
	if err != nil {
		h.t.Fatal(err)
	}
	return issues
}

func TestScheduleNoticePostsOnceWithoutMentions(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{}, notifyInstall)
	for range 3 {
		h.pass(notifyRun(schedule.OccurrenceReady), notifyRun(schedule.OccurrenceWorking))
	}
	if len(h.f.posts) != 1 || h.f.histories != 0 {
		t.Fatalf("%d posts, %d history reads", len(h.f.posts), h.f.histories)
	}
	post := h.f.posts[0]
	mentions, _ := post["allowed_mentions"].(map[string]any)
	if parse, _ := mentions["parse"].([]any); mentions == nil || len(parse) != 0 || mentions["users"] != nil {
		t.Errorf("allowed_mentions %v", post["allowed_mentions"])
	}
	if nonce, _ := post["nonce"].(string); nonce == "" || len(nonce) > 25 || post["enforce_nonce"] != true {
		t.Errorf("nonce %v enforce %v", post["nonce"], post["enforce_nonce"])
	}
	h.restart(time.Hour)
	h.pass(notifyRun(schedule.OccurrenceReady))
	if len(h.f.posts) != 1 || len(h.issues()) != 0 {
		t.Fatalf("%d posts after restart, issues %v", len(h.f.posts), h.issues())
	}
}

// Discord accepted the post but the response was lost. A restart inside the
// nonce window retries with the same nonce, which Discord deduplicates.
func TestLostResponseRetriedWithinNonceWindow(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(20 * time.Second)
	h.pass(notifyRun(schedule.OccurrenceReady))
	if len(h.f.posts) != 2 || len(h.f.messages) != 1 || h.f.posts[0]["nonce"] != h.f.posts[1]["nonce"] || h.f.histories != 0 {
		t.Fatalf("%d posts, %d messages, %d history reads", len(h.f.posts), len(h.f.messages), h.f.histories)
	}
	if len(h.issues()) != 0 {
		t.Fatalf("issues %v", h.issues())
	}
}

// Beyond the nonce window a resend could duplicate, so the notice is held.
func TestLostResponseHeldBeyondNonceWindow(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(2 * time.Minute)
	for range 3 {
		h.pass(notifyRun(schedule.OccurrenceReady))
	}
	issues := h.issues()
	if len(h.f.posts) != 1 || h.f.histories != 0 || len(issues) != 1 || issues[0].Status != "held" || issues[0].Run != strings.Repeat("ab", 32) {
		t.Fatalf("%d posts, %d history reads, issues %+v", len(h.f.posts), h.f.histories, issues)
	}
}

// A 429 proves Discord did not create the message, so a later retry is safe.
func TestRateLimitedPostIsRetried(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{limited: 8}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	if len(h.f.messages) != 0 || len(h.issues()) != 0 {
		t.Fatalf("%d messages, issues %v", len(h.f.messages), h.issues())
	}
	h.restart(2 * time.Minute)
	h.pass(notifyRun(schedule.OccurrenceReady))
	if len(h.f.messages) != 1 || len(h.issues()) != 0 {
		t.Fatalf("%d messages, issues %v", len(h.f.messages), h.issues())
	}
}

func TestRejectedPostFailsVisibly(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{reject: 403}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.clock = h.clock.Add(time.Hour)
	h.pass(notifyRun(schedule.OccurrenceReady))
	issues := h.issues()
	if len(h.f.posts) != 1 || len(issues) != 1 || issues[0].Status != "failed" || !strings.Contains(issues[0].Reason, "403") {
		t.Fatalf("%d posts, issues %+v", len(h.f.posts), issues)
	}
}

// Two connectors for the same guild on one host: only the bound one posts.
func TestOnlyTheBoundInstallationPosts(t *testing.T) {
	f := &fakeNotifyDiscord{}
	bound := newNotifyHarness(t, f, notifyInstall)
	other := newNotifyHarness(t, f, "other-install")
	other.pass(notifyRun(schedule.OccurrenceReady))
	bound.pass(notifyRun(schedule.OccurrenceReady))
	other.pass(notifyRun(schedule.OccurrenceReady))
	if len(f.posts) != 1 || len(other.issues()) != 0 {
		t.Fatalf("%d posts", len(f.posts))
	}
}

// Staleness counts from the run's outcome, not from when the connector saw it.
func TestStaleOutcomeIsNotPosted(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{}, notifyInstall)
	h.clock = notifyDue.Add(48 * time.Hour)
	h.pass(notifyRun(schedule.OccurrenceBlocked))
	if len(h.f.posts) != 0 || len(h.issues()) != 0 {
		t.Fatalf("%d posts, issues %v", len(h.f.posts), h.issues())
	}
	// A notice rate limited until past the cutoff expires visibly.
	h = newNotifyHarness(t, &fakeNotifyDiscord{limited: 8}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceBlocked))
	h.restart(24 * time.Hour)
	h.pass(notifyRun(schedule.OccurrenceBlocked))
	if issues := h.issues(); len(h.f.messages) != 0 || len(issues) != 1 || issues[0].Status != "expired" {
		t.Fatalf("%d messages, issues %+v", len(h.f.messages), issues)
	}
}

func TestScheduleNoticeTargetMustBeAGuildTextChannel(t *testing.T) {
	for _, channel := range []string{
		`{"id":"555","guild_id":"11","type":0}`,
		`{"id":"555","guild_id":"10","type":11,"parent_id":"20","thread_metadata":{}}`,
		`{"id":"555","type":1}`,
	} {
		h := newNotifyHarness(t, &fakeNotifyDiscord{channel: channel}, notifyInstall)
		h.pass(notifyRun(schedule.OccurrenceReady))
		if issues := h.issues(); len(h.f.posts) != 0 || len(issues) != 1 || issues[0].Status != "failed" {
			t.Errorf("%s: %d posts, issues %+v", channel, len(h.f.posts), issues)
		}
	}
}

// The notice channel is not read: a mention there never reaches the dispatcher.
func TestNoticeChannelIsNotIngress(t *testing.T) {
	var writes []string
	c, mgr := teammateTestConnector(t, func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			writes = append(writes, r.Method+" "+r.URL.Path)
		}
		switch r.URL.Path {
		case "/channels/" + notifyChannel:
			_, _ = fmt.Fprint(w, `{"id":"555","guild_id":"10","type":0}`)
		case "/channels/" + notifyChannel + "/permissions/member/99":
			teammateTestPermissions(w)
		default:
			w.WriteHeader(404)
		}
	})
	c.service.Config.ChannelIDs = []string{"20"}
	teammateTestEvent(t, c, 1, "MESSAGE_CREATE", teammateTestMessage("301", notifyChannel, "77", "<@99> run the nightly job", true))
	pending, err := c.service.Store.teammatePending("install")
	if err != nil {
		t.Fatal(err)
	}
	for _, p := range pending {
		_ = c.process(context.Background(), p)
	}
	if len(mgr.admitted) != 0 || len(writes) != 0 {
		t.Fatalf("notice channel message admitted %d, Discord writes %v", len(mgr.admitted), writes)
	}
}

// After an unconfirmed post, a refusal of the retry proves nothing about the
// first post, so the notice is held instead of retried or failed.
func TestRefusedRetryAfterUnconfirmedPostIsHeld(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.f.limited = 8
	h.clock = h.clock.Add(20 * time.Second)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(2 * time.Minute)
	h.pass(notifyRun(schedule.OccurrenceReady))
	issues := h.issues()
	if len(h.f.messages) != 1 || len(issues) != 1 || issues[0].Status != "held" {
		t.Fatalf("%d messages, issues %+v", len(h.f.messages), issues)
	}
	status, err := h.c.service.localStatus(context.Background())
	if err != nil || len(status.ScheduleNotices) != 1 || status.ScheduleNotices[0].Status != "held" {
		t.Fatalf("discord status %+v: %v", status.ScheduleNotices, err)
	}
}

// A slow target check can carry a retry past the nonce window; the retry is
// then held without posting.
func TestSlowTargetCheckDoesNotRetryPastNonceWindow(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(20 * time.Second)
	h.f.onTarget = func() { h.clock = h.clock.Add(2 * time.Minute) }
	h.pass(notifyRun(schedule.OccurrenceReady))
	issues := h.issues()
	if len(h.f.posts) != 1 || len(issues) != 1 || issues[0].Status != "held" {
		t.Fatalf("%d posts, issues %+v", len(h.f.posts), issues)
	}
}

// A first attempt opens its nonce window after the target check, however long that took.
func TestSlowTargetCheckStillAllowsTheFirstPost(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{}, notifyInstall)
	h.f.onTarget = func() { h.clock = h.clock.Add(2 * time.Minute) }
	h.pass(notifyRun(schedule.OccurrenceReady))
	if len(h.f.messages) != 1 || len(h.issues()) != 0 {
		t.Fatalf("%d messages, issues %+v", len(h.f.messages), h.issues())
	}
}

// After downtime the scheduler query no longer returns the run, but the
// ledger still settles what it started.
func TestLedgerSettlesNoticesPastTheScanCutoff(t *testing.T) {
	h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(25 * time.Hour)
	h.pass() // RecentOutcomes returns nothing this late
	if issues := h.issues(); len(h.f.posts) != 1 || len(issues) != 1 || issues[0].Status != "held" {
		t.Fatalf("sending: %d posts, issues %+v", len(h.f.posts), issues)
	}
	h = newNotifyHarness(t, &fakeNotifyDiscord{limited: 8}, notifyInstall)
	h.pass(notifyRun(schedule.OccurrenceReady))
	h.restart(25 * time.Hour)
	h.pass()
	if issues := h.issues(); len(h.f.messages) != 0 || len(issues) != 1 || issues[0].Status != "expired" {
		t.Fatalf("pending: %d messages, issues %+v", len(h.f.messages), issues)
	}
}

// A refused or changed target after an unconfirmed post says nothing about
// that post, so the notice is held, not failed, and nothing is sent.
func TestTargetRejectionDuringRecoveryHolds(t *testing.T) {
	for name, change := range map[string]func(*fakeNotifyDiscord){
		"forbidden": func(f *fakeNotifyDiscord) { f.targetErr = 403 },
		"moved":     func(f *fakeNotifyDiscord) { f.channel = `{"id":"555","guild_id":"11","type":0}` },
	} {
		h := newNotifyHarness(t, &fakeNotifyDiscord{lose: 1}, notifyInstall)
		h.pass(notifyRun(schedule.OccurrenceReady))
		change(h.f)
		h.restart(20 * time.Second)
		h.pass(notifyRun(schedule.OccurrenceReady))
		if issues := h.issues(); len(h.f.posts) != 1 || len(issues) != 1 || issues[0].Status != "held" {
			t.Errorf("%s: %d posts, issues %+v", name, len(h.f.posts), issues)
		}
	}
}
