package discord

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/Nathandela/swarm/internal/schedule"
	"github.com/bwmarrin/discordgo"
	bolt "go.etcd.io/bbolt"
)

// A scheduled job bound to this installation and a channel gets one notice
// per run outcome. The connector only posts there and never reads it.
const (
	scheduleNoticeBucket   = "schedule_notices"
	scheduleNoticeInterval = 30 * time.Second
	scheduleNoticeExpiry   = 24 * time.Hour
	scheduleNoticeRetry    = 10 * time.Second // inside the nonce window
	scheduleNoticeBackoff  = time.Minute      // after a proven non-delivery
	scheduleNoticeLimit    = 2000             // Discord message length, in UTF-16 units
)

const (
	noticePending = "pending" // not posted, or proven not delivered
	noticeSending = "sending" // a post with this nonce may have reached Discord
	noticeSent    = "sent"
	noticeHeld    = "held"    // outcome unknown beyond the nonce window
	noticeFailed  = "failed"  // Discord rejected the target or the post
	noticeExpired = "expired" // not delivered within a day of the outcome
)

var scheduleNoticeText = map[schedule.OccurrenceState]string{
	schedule.OccurrenceReady:      "finished.",
	schedule.OccurrenceIncomplete: "did not finish: the worker stopped without recording a result.",
	schedule.OccurrenceExhausted:  "did not run: none of its agents could start.",
	schedule.OccurrenceBlocked:    "did not run: its workspace was in use by another run or session.",
	schedule.OccurrenceMissed:     "did not run: its scheduled time passed while Swarm was not running.",
}

type scheduleNotice struct {
	Run         string    `json:"run"`
	State       string    `json:"state"`
	Channel     string    `json:"channel"`
	Body        string    `json:"body"`
	Nonce       string    `json:"nonce"`
	OutcomeAt   time.Time `json:"outcome_at"`
	Status      string    `json:"status"`
	WindowStart time.Time `json:"window_start,omitzero"`
	NextAttempt time.Time `json:"next_attempt,omitzero"`
	MessageID   string    `json:"message_id,omitempty"`
	Reason      string    `json:"reason,omitempty"`
}

// ScheduleNoticeIssue is a notice that needs an operator: held, failed or expired.
type ScheduleNoticeIssue struct {
	Run       string    `json:"run"`
	State     string    `json:"state"`
	Channel   string    `json:"channel"`
	Status    string    `json:"status"`
	Reason    string    `json:"reason"`
	OutcomeAt time.Time `json:"outcome_at"`
}

// scheduleNoticeBody uses fixed text per outcome. Only a Ready run adds the
// worker's completion summary and web links. The footer is always kept.
func scheduleNoticeBody(o schedule.Occurrence) (string, bool) {
	text, ok := scheduleNoticeText[o.State]
	if !ok || o.Spec.DiscordChannel == "" || o.Spec.DiscordInstallation == "" || o.RetriesWorkspace() {
		return "", false
	}
	head := "Scheduled job **" + clipUTF16(o.Spec.Name, 100) + "** " + text
	footer := fmt.Sprintf("\nRun %s, due %s UTC. Details: swarm schedule history %s",
		o.ID[:min(12, len(o.ID))], o.DueAt.UTC().Format("2006-01-02 15:04"), clipUTF16(o.JobID, 64))
	var links string
	if c := o.Completion; o.State == schedule.OccurrenceReady && c != nil {
		count := 0
		for _, link := range c.Links {
			u, err := url.Parse(link)
			if count < 5 && err == nil && (u.Scheme == "https" || u.Scheme == "http") && u.Host != "" && len(link) <= 200 && !strings.ContainsAny(link, " \t\r\n") {
				links += "\n" + link
				count++
			}
		}
		room := scheduleNoticeLimit - lengthUTF16(head+links+footer) - 1
		if summary := strings.TrimSpace(c.Summary); summary != "" && room > 3 {
			if clipped := clipUTF16(summary, room); clipped != summary {
				summary = clipUTF16(summary, room-3) + "..."
			}
			head += "\n" + summary
		}
	}
	return head + links + footer, true
}

func scheduleNoticeKey(install string, o schedule.Occurrence) []byte {
	return []byte(install + "\x00" + o.ID + "\x00" + string(o.State))
}

// scheduleNoticePrepare returns the stored notice, creating it the first time.
func (s *Store) scheduleNoticePrepare(key []byte, fresh scheduleNotice) (n scheduleNotice, err error) {
	err = s.db.Update(func(tx *bolt.Tx) error {
		if err := teammateGet(tx.Bucket([]byte(scheduleNoticeBucket)), key, &n); !errors.Is(err, ErrNotFound) {
			return err
		}
		n = fresh
		return putJSON(tx, scheduleNoticeBucket, key, n)
	})
	return n, err
}

func (s *Store) scheduleNoticeSave(key []byte, n scheduleNotice) error {
	return s.db.Update(func(tx *bolt.Tx) error { return putJSON(tx, scheduleNoticeBucket, key, n) })
}

func (s *Store) scheduleNoticeIssues(install string) (issues []ScheduleNoticeIssue, err error) {
	prefix := install + "\x00"
	err = s.db.View(func(tx *bolt.Tx) error {
		b := tx.Bucket([]byte(scheduleNoticeBucket))
		c := b.Cursor()
		for k, v := c.Seek([]byte(prefix)); k != nil && strings.HasPrefix(string(k), prefix); k, v = c.Next() {
			var n scheduleNotice
			if err := json.Unmarshal(v, &n); err != nil {
				return err
			}
			if n.Status == noticeHeld || n.Status == noticeFailed || n.Status == noticeExpired {
				issues = append(issues, ScheduleNoticeIssue{n.Run, n.State, n.Channel, n.Status, n.Reason, n.OutcomeAt})
			}
		}
		return nil
	})
	return issues, err
}

func (t *teammateConnector) watchScheduleRuns(ctx context.Context, stateDir string) {
	tick := time.NewTicker(scheduleNoticeInterval)
	defer tick.Stop()
	for {
		if store, err := schedule.OpenExisting(stateDir); err == nil {
			if runs, err := store.RecentOutcomes(t.service.Now().Add(-scheduleNoticeExpiry)); err == nil {
				t.notifyScheduleRuns(ctx, runs)
			}
		}
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
		}
	}
}

func (t *teammateConnector) notifyScheduleRuns(ctx context.Context, runs []schedule.Occurrence) {
	install := t.service.Config.InstallationID
	for _, o := range runs {
		body, ok := scheduleNoticeBody(o)
		key := scheduleNoticeKey(install, o)
		if !ok || o.Spec.DiscordInstallation != install || t.service.Now().Sub(o.OutcomeAt()) > scheduleNoticeExpiry {
			continue // discovered too late; never backfilled
		}
		sum := sha256.Sum256(key)
		_, _ = t.service.Store.scheduleNoticePrepare(key, scheduleNotice{Run: o.ID, State: string(o.State), Channel: o.Spec.DiscordChannel,
			Body: body, Nonce: hex.EncodeToString(sum[:])[:25], OutcomeAt: o.OutcomeAt(), Status: noticePending})
	}
	// Advance every unsettled notice from the ledger alone, including runs the
	// scheduler query no longer returns after downtime.
	open, err := t.service.Store.scheduleNoticesOpen(install)
	if err != nil {
		return
	}
	for key, n := range open {
		if ctx.Err() != nil {
			return
		}
		if t.advanceScheduleNotice(ctx, []byte(key), &n) {
			_ = t.service.Store.scheduleNoticeSave([]byte(key), n)
		}
	}
}

func (s *Store) scheduleNoticesOpen(install string) (map[string]scheduleNotice, error) {
	open := map[string]scheduleNotice{}
	prefix := install + "\x00"
	err := s.db.View(func(tx *bolt.Tx) error {
		c := tx.Bucket([]byte(scheduleNoticeBucket)).Cursor()
		for k, v := c.Seek([]byte(prefix)); k != nil && strings.HasPrefix(string(k), prefix); k, v = c.Next() {
			var n scheduleNotice
			if err := json.Unmarshal(v, &n); err != nil {
				return err
			}
			if n.Status == noticePending || n.Status == noticeSending {
				open[string(k)] = n
			}
		}
		return nil
	})
	return open, err
}

// advanceScheduleNotice moves a notice one step and reports whether it changed.
// A nonce is reused only inside its enforce_nonce window; past it, an
// unconfirmed post is held rather than risk a duplicate.
func (t *teammateConnector) advanceScheduleNotice(ctx context.Context, key []byte, n *scheduleNotice) bool {
	now := t.service.Now()
	switch {
	case n.Status != noticePending && n.Status != noticeSending:
		return false
	case n.Status == noticeSending && now.Sub(n.WindowStart) >= teammateNonceWindow:
		n.Status, n.Reason = noticeHeld, "Discord did not confirm the post. Check the channel before posting it yourself."
		return true
	case n.Status == noticePending && now.Sub(n.OutcomeAt) > scheduleNoticeExpiry:
		n.Status, n.Reason = noticeExpired, "Not delivered within a day of the run's outcome."
		return true
	case now.Before(n.NextAttempt) || !snowflake(n.Channel):
		return false
	}
	var channel discordgo.Channel
	err := t.client.REST(ctx, http.MethodGet, "/channels/"+n.Channel, nil, &channel)
	var status discordAPIError
	refused := ""
	switch {
	case errors.As(err, &status) && status >= 400 && status < 500:
		refused = fmt.Sprintf("Discord refused the target channel (status %d).", int(status))
	case err != nil:
		n.NextAttempt = now.Add(scheduleNoticeRetry)
		return true
	case channel.ID != n.Channel || !containsID(t.service.Config.GuildIDs, channel.GuildID) ||
		channel.Type != discordgo.ChannelTypeGuildText && channel.Type != discordgo.ChannelTypeGuildNews:
		refused = "The target is not a text channel in this connector's guilds."
	}
	if refused != "" && n.Status == noticeSending {
		// This says nothing about the earlier unconfirmed post.
		n.Status, n.Reason = noticeHeld, refused+" An earlier post was not confirmed; check the channel."
		return true
	}
	if refused != "" {
		n.Status, n.Reason = noticeFailed, refused
		return true
	}
	// The target check may be slow: the window opens, and is checked, after it.
	first := n.Status == noticePending
	if first {
		n.Status, n.WindowStart = noticeSending, t.service.Now()
	}
	// The attempt is durable before Discord sees it.
	if t.service.Store.scheduleNoticeSave(key, *n) != nil {
		return false
	}
	now = t.service.Now()
	remaining := n.WindowStart.Add(teammateNonceWindow).Sub(now)
	if remaining <= 0 {
		if first {
			n.Status, n.NextAttempt = noticePending, now // nothing was posted
		} else {
			n.Status, n.Reason = noticeHeld, "Discord did not confirm the post. Check the channel before posting it yourself."
		}
		return true
	}
	postCtx, cancel := context.WithTimeout(ctx, remaining)
	m, err := t.client.postMessageWithFiles(postCtx, Outbound{Route: Route{GuildID: channel.GuildID, ChannelID: n.Channel}, Text: n.Body, Nonce: n.Nonce}, "", nil, nil)
	cancel()
	if err == nil && (m.ChannelID != n.Channel || m.Author == nil || m.Author.ID != t.service.botUserID() || !snowflake(m.ID)) {
		err = ErrConflict
	}
	var limited discordRateLimited
	switch {
	case err == nil:
		n.Status, n.MessageID, n.Reason = noticeSent, m.ID, ""
	case first && errors.As(err, &limited):
		// Only a refused first post proves nothing was delivered.
		n.Status, n.NextAttempt, n.Reason = noticePending, now.Add(scheduleNoticeBackoff), "Discord rate limited the post."
	case first && errors.As(err, &status) && status >= 400 && status < 500:
		n.Status, n.Reason = noticeFailed, fmt.Sprintf("Discord rejected the post (status %d).", int(status))
	default:
		n.NextAttempt, n.Reason = now.Add(scheduleNoticeRetry), "Discord has not confirmed the post."
	}
	return true
}
