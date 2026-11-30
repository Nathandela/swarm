package discord

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/Nathandela/swarm/internal/schedule"
	"github.com/bwmarrin/discordgo"
	bolt "go.etcd.io/bbolt"
)

// Scheduled jobs that name a Discord channel get one notice per run state.
// The connector only posts there; the channel is never added to its ingress.
const (
	scheduleNoticeBucket   = "schedule_notices"
	scheduleNoticeInterval = 30 * time.Second
	scheduleNoticeRetry    = time.Minute
	scheduleNoticeExpiry   = 24 * time.Hour
)

type scheduleNotice struct {
	Channel   string    `json:"channel"`
	Body      string    `json:"body"`
	Nonce     string    `json:"nonce"`
	Prepared  time.Time `json:"prepared"`
	Attempted time.Time `json:"attempted,omitzero"`
	MessageID string    `json:"message_id,omitempty"`
	Abandoned bool      `json:"abandoned,omitempty"`
	Error     string    `json:"error,omitempty"`
}

var scheduleNoticeStates = map[schedule.OccurrenceState]bool{
	schedule.OccurrenceReady: true, schedule.OccurrenceIncomplete: true, schedule.OccurrenceExhausted: true,
	schedule.OccurrenceBlocked: true, schedule.OccurrenceMissed: true, schedule.OccurrenceAttention: true,
}

// scheduleNoticeBody relays only the worker's completion summary and web links,
// or Swarm's own detail for a run that did not finish.
func scheduleNoticeBody(o schedule.Occurrence) (string, bool) {
	if o.Spec.DiscordChannel == "" || !scheduleNoticeStates[o.State] || o.RetriesWorkspace() {
		return "", false
	}
	var b strings.Builder
	if o.State == schedule.OccurrenceReady {
		fmt.Fprintf(&b, "Scheduled job **%s** finished.\n", o.Spec.Name)
		if c := o.Completion; c != nil {
			b.WriteString(clipRunes(strings.TrimSpace(c.Summary), 1400) + "\n")
			for i, link := range c.Links {
				if u, err := url.Parse(link); i < 5 && err == nil && (u.Scheme == "https" || u.Scheme == "http") && u.Host != "" && len(link) <= 200 && !strings.ContainsAny(link, " \n") {
					b.WriteString(link + "\n")
				}
			}
		}
	} else {
		fmt.Fprintf(&b, "Scheduled job **%s** did not finish: %s.\n%s\n", o.Spec.Name, o.State, clipRunes(o.Detail, 200))
	}
	fmt.Fprintf(&b, "Run %s, due %s UTC", o.ID[:min(12, len(o.ID))], o.DueAt.UTC().Format("2006-01-02 15:04"))
	return b.String(), true
}

func clipRunes(s string, n int) string {
	if r := []rune(s); len(r) > n {
		return string(r[:n-3]) + "..."
	}
	return s
}

func scheduleNoticeKey(install string, o schedule.Occurrence) []byte {
	return []byte(install + "\x00" + o.ID + "\x00" + string(o.State))
}

func (s *Store) scheduleNotice(key []byte) (n scheduleNotice, err error) {
	err = s.db.View(func(tx *bolt.Tx) error { return teammateGet(tx.Bucket([]byte(scheduleNoticeBucket)), key, &n) })
	return n, err
}

// prepareScheduleNotice fixes the body and nonce the first time a run state is seen.
func (s *Store) prepareScheduleNotice(key []byte, fresh scheduleNotice) (n scheduleNotice, err error) {
	err = s.db.Update(func(tx *bolt.Tx) error {
		b := tx.Bucket([]byte(scheduleNoticeBucket))
		if err := teammateGet(b, key, &n); !errors.Is(err, ErrNotFound) {
			return err
		}
		n = fresh
		return putJSON(tx, scheduleNoticeBucket, key, n)
	})
	return n, err
}

func (s *Store) saveScheduleNotice(key []byte, n scheduleNotice) error {
	return s.db.Update(func(tx *bolt.Tx) error { return putJSON(tx, scheduleNoticeBucket, key, n) })
}

func (t *teammateConnector) watchScheduleRuns(ctx context.Context, stateDir string) {
	tick := time.NewTicker(scheduleNoticeInterval)
	defer tick.Stop()
	for {
		if store, err := schedule.Open(stateDir); err == nil {
			if runs, err := store.History(""); err == nil {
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
	store, install, now := t.service.Store, t.service.Config.InstallationID, t.service.Now()
	for _, o := range runs {
		body, ok := scheduleNoticeBody(o)
		if !ok || ctx.Err() != nil {
			continue
		}
		key := scheduleNoticeKey(install, o)
		sum := sha256.Sum256(key)
		n, err := store.prepareScheduleNotice(key, scheduleNotice{Channel: o.Spec.DiscordChannel, Body: body, Nonce: hex.EncodeToString(sum[:])[:25], Prepared: now})
		if err != nil || n.MessageID != "" || n.Abandoned || !n.Attempted.IsZero() && now.Sub(n.Attempted) < scheduleNoticeRetry {
			continue
		}
		if now.Sub(n.Prepared) > scheduleNoticeExpiry {
			n.Abandoned = true
		} else {
			n.MessageID, n.Error = t.deliverScheduleNotice(ctx, key, &n)
		}
		_ = store.saveScheduleNotice(key, n)
	}
}

// deliverScheduleNotice posts once. After any earlier attempt it first looks
// for that post in the channel, since a lost response may hide a delivery.
func (t *teammateConnector) deliverScheduleNotice(ctx context.Context, key []byte, n *scheduleNotice) (string, string) {
	var channel discordgo.Channel
	err := t.client.REST(ctx, http.MethodGet, "/channels/"+n.Channel, nil, &channel)
	if err == nil && (channel.ID != n.Channel || !containsID(t.service.Config.GuildIDs, channel.GuildID) ||
		channel.Type != discordgo.ChannelTypeGuildText && channel.Type != discordgo.ChannelTypeGuildNews) {
		err = ErrNotAuthorized
	}
	if err != nil {
		return "", err.Error()
	}
	bot := t.service.botUserID()
	if !n.Attempted.IsZero() {
		var history []discordgo.Message
		after := strconv.FormatInt((n.Prepared.Add(-time.Minute).UnixMilli()-1420070400000)<<22, 10)
		query := url.Values{"limit": {"100"}, "after": {after}}
		if err := t.client.rest(ctx, http.MethodGet, "/channels/"+n.Channel+"/messages", query, nil, &history); err != nil {
			return "", err.Error()
		}
		for _, m := range history {
			if m.Author != nil && m.Author.ID == bot && m.Content == n.Body {
				return m.ID, ""
			}
		}
	}
	n.Attempted = t.service.Now()
	if err := t.service.Store.saveScheduleNotice(key, *n); err != nil {
		return "", err.Error()
	}
	m, err := t.client.postMessageWithFiles(ctx, Outbound{Route: Route{GuildID: channel.GuildID, ChannelID: n.Channel}, Text: n.Body, Nonce: n.Nonce}, "", nil, nil)
	if err == nil && (m.ChannelID != n.Channel || m.Author == nil || m.Author.ID != bot || !snowflake(m.ID)) {
		err = ErrConflict
	}
	if err != nil {
		return "", err.Error()
	}
	return m.ID, ""
}
