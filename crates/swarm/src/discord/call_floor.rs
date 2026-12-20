//! Bounded isolated utterances and personal interruption on raw 20 ms media frames.
use std::time::{Duration, Instant};

pub(super) const FRAME_BYTES: usize = 960;
const TEAM_QUIET: Duration = Duration::from_millis(420);
const PERSONAL_QUIET: Duration = Duration::from_millis(850);
pub(super) const MAX_FRAME_AGE: Duration = Duration::from_millis(120);
const MAX_DURATION: Duration = Duration::from_secs(20);
const MAX_UTTERANCE: usize = 1000 * FRAME_BYTES;

pub(super) struct Floor {
    team: bool,
    turn: Option<Utterance>,
    gap: Option<Instant>,
    occupied: usize,
    invalid: bool,
    interrupted: bool,
}

pub(super) struct Utterance {
    pub(super) speaker: String,
    first_voice: Instant,
    pub(super) last_voice: Instant,
    pub(super) pcm: Vec<u8>,
    voiced: usize,
}

pub(super) struct Ingress {
    pub(super) complete: Option<Utterance>,
    pub(super) started: bool,
    pub(super) interrupt: bool,
    pub(super) voiced: bool,
}

impl Floor {
    pub(super) fn new(team: bool) -> Self {
        Self {
            team,
            turn: None,
            gap: None,
            occupied: 0,
            invalid: false,
            interrupted: false,
        }
    }

    fn pause(&self) -> Duration {
        if self.team {
            TEAM_QUIET
        } else {
            PERSONAL_QUIET
        }
    }

    pub(super) fn quiet(&self, now: Instant) -> bool {
        self.gap
            .or_else(|| self.turn.as_ref().map(|turn| turn.last_voice))
            .is_none_or(|last| now >= last + self.pause())
    }

    pub(super) fn discard(&mut self, now: Instant) {
        *self = Self::new(self.team);
        self.gap = Some(now);
    }

    pub(super) fn settle(&mut self, now: Instant) -> Option<Utterance> {
        if !self.quiet(now) {
            return None;
        }
        let invalid = std::mem::take(&mut self.invalid);
        self.gap = None;
        self.occupied = 0;
        self.interrupted = false;
        self.turn.take().filter(|turn| !invalid && turn.voiced >= 5)
    }

    pub(super) fn push(&mut self, speaker: &str, pcm: &[u8; FRAME_BYTES], now: Instant) -> Ingress {
        let complete = self.settle(now);
        let signal = signal_samples(pcm);
        let voiced = signal > 0;
        // A missing word can reverse the request. Ignore the entire suffix through a full pause.
        if self.gap.is_some() {
            if voiced {
                self.gap = Some(now);
            }
            return Ingress {
                complete: None,
                started: false,
                interrupt: false,
                voiced: false,
            };
        }
        let started = voiced && self.turn.is_none();
        if started {
            self.turn = Some(Utterance {
                speaker: speaker.into(),
                first_voice: now,
                last_voice: now,
                pcm: Vec::new(),
                voiced: 0,
            });
        }
        let mut interrupt = false;
        if let Some(turn) = &mut self.turn {
            if voiced {
                // The helper omits Opus silence. Never join pulses across its stale-frame window.
                if now.duration_since(turn.last_voice) > MAX_FRAME_AGE {
                    self.occupied = 0;
                }
                turn.last_voice = now;
                turn.voiced += 1;
                self.invalid |=
                    turn.speaker != speaker || now.duration_since(turn.first_voice) >= MAX_DURATION;
                self.occupied = self.occupied.saturating_add(signal);
                if !self.invalid
                    && !self.team
                    && self.occupied > FRAME_BYTES / 2
                    && !self.interrupted
                {
                    self.interrupted = true;
                    interrupt = true;
                }
            } else {
                self.occupied = 0;
            }
            if turn.speaker == speaker && !self.invalid {
                if turn.pcm.len() + FRAME_BYTES > MAX_UTTERANCE {
                    self.invalid = true;
                    turn.pcm.clear();
                } else {
                    turn.pcm.extend_from_slice(pcm);
                }
            }
        }
        Ingress {
            complete,
            started,
            interrupt,
            voiced,
        }
    }
}

// One millisecond bins bound the contribution of a sparse pulse independently of frame alignment.
fn signal_samples(pcm: &[u8; FRAME_BYTES]) -> usize {
    let (mut hits, mut occupied, mut previous) = (0, 0, None);
    for (index, sample) in pcm.as_chunks::<2>().0.iter().enumerate() {
        if i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs() > 420 {
            hits += 1;
            occupied += previous
                .filter(|prev| index / 24 == prev / 24)
                .map_or(1, |prev| index - prev);
            previous = Some(index);
        }
    }
    if hits < 24 { 0 } else { occupied }
}

pub(super) fn authorized_words(text: &str, team: bool) -> Option<&str> {
    let text = text.trim();
    let text = if team { addressed_words(text)? } else { text };
    (!text.is_empty() && text.len() <= 4096 && !text.contains('\0')).then_some(text)
}

fn addressed_words(text: &str) -> Option<&str> {
    const PUNCTUATION: &str = ",.:!?;—–";
    let delimiter = |ch: char| ch.is_whitespace() || PUNCTUATION.contains(ch);
    let mut words = text;
    let mut greeted = false;
    if text
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("hey"))
        && text[3..].starts_with(delimiter)
    {
        words = text[3..].trim_start_matches(delimiter);
        greeted = true;
    }
    let address = "dispatcher";
    if !words
        .get(..address.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(address))
    {
        return None;
    }
    let tail = &words[address.len()..];
    if !tail.starts_with(delimiter)
        || !greeted && !tail.trim_start().starts_with(|ch| PUNCTUATION.contains(ch))
    {
        return None;
    }
    Some(tail.trim_start_matches(delimiter))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulse(start: usize, end: usize) -> [u8; FRAME_BYTES] {
        let mut pcm = [0; FRAME_BYTES];
        for sample in pcm
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .skip(start)
            .take(end - start)
        {
            sample.copy_from_slice(&1000_i16.to_le_bytes());
        }
        pcm
    }

    #[test]
    fn missing_audio_discards_both_sides_of_a_turn_until_a_full_pause() {
        let mut floor = Floor::new(false);
        let frame = Duration::from_millis(20);
        let mut now = Instant::now();
        let words = pulse(0, 480);
        for _ in 0..6 {
            floor.push("owner", &words, now);
            now += frame;
        }
        floor.discard(now);
        assert!(!floor.quiet(now));
        for _ in 0..50 {
            now += frame;
            let tail = floor.push("owner", &words, now);
            assert!(!tail.interrupt && !tail.voiced && tail.complete.is_none());
        }
        assert!(!floor.quiet(now + PERSONAL_QUIET - Duration::from_millis(1)));
        assert!(floor.quiet(now + PERSONAL_QUIET));
        assert!(floor.settle(now + PERSONAL_QUIET).is_none());
        now += PERSONAL_QUIET;
        for _ in 0..5 {
            assert!(floor.push("owner", &words, now).voiced);
            now += frame;
        }
        let turn = floor.settle(now + PERSONAL_QUIET).unwrap();
        assert_eq!(turn.pcm.len(), 5 * FRAME_BYTES);
    }

    #[test]
    fn clicks_do_not_interrupt_for_any_subframe_alignment() {
        let now = Instant::now();
        let period = Duration::from_millis(20);
        for offset in 0..480 {
            let mut floor = Floor::new(false);
            assert!(!floor.push("owner", &pulse(offset, 480), now).interrupt);
            assert!(
                !floor
                    .push("owner", &pulse(0, offset), now + period)
                    .interrupt
            );
            assert!(floor.settle(now + PERSONAL_QUIET + period).is_none());
        }
        let mut floor = Floor::new(false);
        assert!(floor.push("owner", &pulse(0, 480), now).voiced);
        assert!(floor.push("owner", &pulse(0, 480), now + period).interrupt);
        assert!(
            !floor
                .push("owner", &pulse(0, 480), now + period * 2)
                .interrupt
        );
    }

    #[test]
    fn brief_stops_interrupt_once_at_every_sample_alignment() {
        let now = Instant::now();
        let frame = Duration::from_millis(20);
        for offset in 0..480 {
            let mut floor = Floor::new(false);
            let first = floor.push("owner", &pulse(offset, 480), now);
            assert!(!first.interrupt);
            let speech = pulse(0, 480);
            let second = floor.push("owner", &speech, now + frame);
            let third = floor.push("owner", &speech, now + frame * 2);
            assert_eq!(second.interrupt, first.voiced);
            assert_eq!(third.interrupt, !first.voiced);
            assert!(!floor.push("owner", &speech, now + frame * 3).interrupt);
        }
    }

    #[test]
    fn separate_clicks_do_not_combine_when_opus_silence_is_omitted() {
        let mut floor = Floor::new(false);
        let now = Instant::now();
        let pulse = pulse(0, 480);
        assert!(!floor.push("owner", &pulse, now).interrupt);
        let later = now + Duration::from_millis(200);
        assert!(!floor.push("owner", &pulse, later).interrupt);
        assert!(
            floor
                .push("owner", &pulse, later + Duration::from_millis(20))
                .interrupt
        );
    }

    #[test]
    fn sparse_speech_hits_wall_clock_limit_even_with_room_left_for_pcm() {
        let now = Instant::now();
        let frame = pulse(0, 480);
        for (team, delay) in [(true, TEAM_QUIET), (false, PERSONAL_QUIET)] {
            let mut floor = Floor::new(team);
            for n in 0..=100 {
                floor.push("one", &frame, now + Duration::from_millis(200 * n));
            }
            let next = now + Duration::from_secs(20) + delay;
            assert!(floor.settle(next).is_none());
            for n in 0..5 {
                floor.push("one", &frame, next + Duration::from_millis(20 * n));
            }
            assert_eq!(
                floor
                    .settle(next + delay + Duration::from_millis(80))
                    .unwrap()
                    .pcm
                    .len(),
                5 * FRAME_BYTES
            );
        }
    }

    #[test]
    fn team_capture_starts_once_and_rotates_at_exact_quiet_boundary() {
        let now = Instant::now();
        let frame = pulse(0, 480);
        let mut floor = Floor::new(true);
        assert!(!floor.push("one", &[0; FRAME_BYTES], now).started);
        for n in 0..5 {
            let progress = floor.push("one", &frame, now + Duration::from_millis(20 * n));
            assert_eq!(progress.started, n == 0);
            assert!(!progress.interrupt);
        }
        let boundary = now + Duration::from_millis(80) + TEAM_QUIET;
        assert!(!floor.quiet(boundary - Duration::from_nanos(1)));
        let next = floor.push("two", &frame, boundary);
        assert_eq!(next.complete.unwrap().speaker, "one");
        assert!(next.started && !next.interrupt && !floor.quiet(boundary));
    }

    #[test]
    fn overlapping_turns_are_discarded_and_address_is_explicit() {
        let now = Instant::now();
        let mut floor = Floor::new(true);
        let mut send = |speaker, start: u64| {
            for n in 0..5 {
                let at = now + Duration::from_millis(start + n * 20);
                let progress = floor.push(speaker, &pulse(0, 480), at);
                assert!(progress.voiced && !progress.interrupt && progress.complete.is_none());
            }
        };
        send("first", 0);
        send("second", 100);
        assert!(floor.settle(now + Duration::from_secs(1)).is_none());
        for n in 0..5 {
            floor.push(
                "second",
                &pulse(0, 480),
                now + Duration::from_millis(1100 + n * 20),
            );
        }
        let turn = floor.settle(now + Duration::from_millis(1600)).unwrap();
        assert_eq!(turn.speaker, "second");
        assert_eq!(turn.pcm.len(), FRAME_BYTES * 5);
        for text in [
            "Dispatcher is useful",
            "they said hey dispatcher, help",
            "Dispatcherish, check",
        ] {
            assert_eq!(authorized_words(text, true), None);
        }
        assert_eq!(
            authorized_words(" Hey dispatcher — check the build. ", true),
            Some("check the build.")
        );
        assert_eq!(
            authorized_words("Dispatcher: check the build", true),
            Some("check the build")
        );
        assert_eq!(
            authorized_words("check the build", false),
            Some("check the build")
        );
    }
}
