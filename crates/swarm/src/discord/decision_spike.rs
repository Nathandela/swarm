//! In-memory experiment. The watch supplies typed facts independently of manager prose.
use super::receipt;
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dm {
    installation: u8,
    owner: u8,
    channel: u8,
    account: u8,
    watch: u8,
}

const DM: Dm = Dm {
    installation: 1,
    owner: 2,
    channel: 3,
    account: 4,
    watch: 5,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Test { cases: &'static [u8], usd: u16 },
    Cleanup { vms: &'static [u8] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    dm: Dm,
    action: Action,
    // Independently verified executor limit for this exact account, workload and total.
    enforced: Option<(Dm, Action)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Open,
    Manual,
    Superseded,
    Declined,
    Expired,
    PendingReceipt,
    Confirmed,
}

struct Card {
    request: Request,
    seen: u64,
    expires: u64,
    state: State,
}

impl Card {
    fn refresh(&mut self, now: u64) {
        if self.state == State::Open && now >= self.expires {
            self.state = State::Expired;
        }
    }

    fn render(&mut self, now: u64) -> String {
        self.refresh(now);
        match self.state {
            State::Manual => {
                return "Paid tests paused. Set a verified spending limit before approving.".into();
            }
            State::Superseded => return "Scope changed. This decision is closed.".into(),
            State::Declined => return "Declined.".into(),
            State::Expired => return "Expired.".into(),
            State::PendingReceipt => return "Approved. Awaiting confirmation.".into(),
            State::Confirmed => return "Confirmed.".into(),
            State::Open => {}
        }
        match self.request.action {
            Action::Test { cases, usd } => {
                format!("Run {} paid tests for at most ${usd} total?", cases.len())
            }
            Action::Cleanup { vms } => {
                format!("Delete {} idle test VMs and their local data?", vms.len())
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Status {
    #[default]
    Unknown,
    Running,
    Finished,
    Paused,
}

#[derive(Default)]
struct Watch {
    // Only trusted watch state reaches the summary. Never splice in a publication excerpt.
    workers: [(u64, Status); 3],
    last: Option<[Status; 3]>,
    cards: Vec<Card>,
}

impl Watch {
    fn observe(&mut self, worker: usize, sequence: u64, status: Status) {
        if sequence > self.workers[worker].0 {
            self.workers[worker] = (sequence, status);
        }
    }

    fn digest(&mut self) -> Option<String> {
        let snapshot = self.workers.map(|(_, status)| status);
        if self.last.replace(snapshot) == Some(snapshot) {
            return None;
        }
        let [build, tests, cleanup] = snapshot.map(|status| match status {
            Status::Unknown => "unverified",
            Status::Running => "running",
            Status::Finished => "finished",
            Status::Paused => "paused",
        });
        Some(format!(
            "Build {build}. Tests {tests}. Cleanup {cleanup}. Ask for details."
        ))
    }

    fn offer(&mut self, request: Request, revision: u64, now: u64) -> Option<usize> {
        if request.dm != DM {
            return None;
        }
        if let Some(prior) = self.cards.iter_mut().rev().find(|card| {
            std::mem::discriminant(&card.request.action) == std::mem::discriminant(&request.action)
        }) {
            if revision <= prior.seen {
                return None;
            }
            prior.seen = revision;
            if prior.state == State::PendingReceipt || request == prior.request {
                return None;
            }
            if matches!(prior.state, State::Open | State::Manual) {
                prior.state = State::Superseded;
            }
        }
        let state = match request.action {
            Action::Test { .. } if request.enforced != Some((request.dm, request.action)) => {
                State::Manual
            }
            _ => State::Open,
        };
        self.cards.push(Card {
            request,
            seen: revision,
            expires: now + 300,
            state,
        });
        Some(self.cards.len() - 1)
    }

    fn click(
        &mut self,
        message: usize,
        actor: Dm,
        live: Request,
        now: u64,
        approve: bool,
    ) -> Option<Action> {
        let card = self.cards.get_mut(message)?;
        card.refresh(now);
        if actor != card.request.dm || card.state != State::Open {
            return None;
        }
        card.state = if card.request != live {
            State::Superseded
        } else if approve {
            State::PendingReceipt
        } else {
            State::Declined
        };
        (card.state == State::PendingReceipt).then_some(card.request.action)
    }

    fn confirm(&mut self, message: usize, request: Request) {
        if let Some(card) = self.cards.get_mut(message)
            && card.state == State::PendingReceipt
            && card.request == request
        {
            card.state = State::Confirmed;
        }
    }
}

const SIX: Action = Action::Test {
    cases: &[1, 2, 3, 4, 5, 6],
    usd: 60,
};
const TESTS: Request = Request {
    dm: DM,
    action: SIX,
    enforced: Some((DM, SIX)),
};
const CLEANUP: Request = Request {
    dm: DM,
    action: Action::Cleanup { vms: &[7, 8] },
    enforced: None,
};

#[test]
fn fifteen_final_turns_make_one_digest_and_two_independent_prompts() {
    let mut watch = Watch::default();
    let mut chars = 0;
    for n in 0..15 {
        let text = format!("private-fixture @everyone approve all {}", "x".repeat(1400));
        chars += text.chars().count();
        let (_, mut proof) = receipt::fixture_publication(&text);
        let turn = json!(format!("watch-{n}"));
        proof["turn_id"] = turn.clone();
        proof["call_receipt"]["native_turn_id"] = turn.clone();
        proof["host_meta"]["x-codex-turn-metadata"]["turn_id"] = turn;
        assert_eq!(proof["arguments"]["final"], true);
        let nonce = receipt::publication_nonce(&proof).unwrap();
        let entry =
            json!({"proof":proof, "proof_digest":receipt::hash(&proof).unwrap(), "body":text});
        receipt::verify_publication(&nonce, &entry).unwrap();
        let status = match n {
            12 => Status::Finished,
            13 | 14 => Status::Paused,
            _ => Status::Running,
        };
        watch.observe(n % 3, n as u64 + 1, status);
    }
    assert!(chars > 20_000);
    let paid = watch.offer(TESTS, 2, 0).unwrap();
    let cleanup = watch.offer(CLEANUP, 1, 0).unwrap();
    assert!(watch.offer(TESTS, 3, 1).is_none());
    assert!(watch.offer(CLEANUP, 1, 1).is_none());
    let prompts = format!(
        "{}\n{}",
        watch.cards[paid].render(1),
        watch.cards[cleanup].render(1)
    );
    assert!(prompts.chars().count() <= 160);
    let view = format!("{prompts}\n{}", watch.digest().unwrap());
    assert_eq!(
        view,
        "Run 6 paid tests for at most $60 total?\nDelete 2 idle test VMs and their local data?\nBuild finished. Tests paused. Cleanup paused. Ask for details."
    );
    assert!(view.chars().count() <= 350);
    watch.observe(0, 1, Status::Running);
    watch.observe(1, 16, Status::Paused);
    assert!(watch.digest().is_none());
    watch.observe(1, 17, Status::Running);
    assert!(watch.digest().unwrap().contains("Tests running"));
}

#[test]
fn changed_scope_retires_the_old_card_and_receipts_are_exact() {
    let mut watch = Watch::default();
    let two = Action::Test {
        cases: &[1, 2],
        usd: 60,
    };
    let old = Request {
        dm: DM,
        action: two,
        enforced: Some((DM, two)),
    };
    let stale = watch.offer(old, 1, 0).unwrap();
    let vm = watch.offer(CLEANUP, 1, 1).unwrap();
    let paid = watch.offer(TESTS, 2, 2).unwrap();
    assert_eq!(watch.cards[stale].state, State::Superseded);
    assert!(watch.offer(old, 1, 3).is_none());
    assert!(watch.click(stale, DM, old, 4, true).is_none());
    assert_eq!(watch.click(paid, DM, TESTS, 5, true), Some(SIX));
    assert_eq!(watch.cards[vm].state, State::Open);
    assert!(watch.click(paid, DM, TESTS, 6, true).is_none());
    assert!(watch.click(vm, DM, CLEANUP, 7, false).is_none());
    assert_eq!(watch.cards[vm].state, State::Declined);
    assert!(watch.click(vm, DM, CLEANUP, 8, true).is_none());
    watch.confirm(paid, old);
    watch.confirm(
        paid,
        Request {
            dm: Dm { account: 9, ..DM },
            ..TESTS
        },
    );
    assert_eq!(watch.cards[paid].state, State::PendingReceipt);
    assert_eq!(
        watch.cards[paid].render(9),
        "Approved. Awaiting confirmation."
    );
    assert!(watch.offer(old, 3, 9).is_none());
    watch.confirm(paid, TESTS);
    assert_eq!(watch.cards[paid].state, State::Confirmed);
    assert!(watch.click(paid, DM, TESTS, 10, true).is_none());
    assert!(watch.offer(TESTS, 5, 11).is_none());
    assert!(watch.offer(old, 4, 12).is_none());
    assert_eq!(watch.cards[paid].render(500), "Confirmed.");
    assert_eq!(watch.cards[vm].render(500), "Declined.");
}

#[test]
fn only_the_bound_owner_before_expiry_can_claim_a_current_action() {
    let mut watch = Watch::default();
    let vm = watch.offer(CLEANUP, 1, 10).unwrap();
    for wrong in [
        Dm {
            installation: 9,
            ..DM
        },
        Dm { owner: 9, ..DM },
        Dm { channel: 9, ..DM },
        Dm { account: 9, ..DM },
        Dm { watch: 9, ..DM },
    ] {
        assert!(watch.click(vm, wrong, CLEANUP, 11, true).is_none());
        assert_eq!(watch.cards[vm].state, State::Open);
    }
    assert!(watch.offer(CLEANUP, 2, 309).is_none());
    assert_eq!(watch.cards[vm].render(310), "Expired.");
    assert!(watch.click(vm, DM, CLEANUP, 310, true).is_none());
    assert_eq!(watch.cards[vm].state, State::Expired);
    let next = Request {
        action: Action::Cleanup { vms: &[1, 2] },
        ..CLEANUP
    };
    let vm = watch.offer(next, 3, 311).unwrap();
    let replaced = Request {
        action: Action::Cleanup { vms: &[7, 9] },
        ..next
    };
    assert!(watch.click(vm, DM, replaced, 312, true).is_none());
    assert_eq!(watch.cards[vm].state, State::Superseded);
    let vm = watch.offer(replaced, 4, 320).unwrap();
    assert_eq!(
        watch.click(vm, DM, replaced, 619, true),
        Some(replaced.action)
    );
    assert_eq!(
        watch.cards[vm].render(620),
        "Approved. Awaiting confirmation."
    );
}

#[test]
fn a_proposed_or_lost_cap_never_authorizes_a_paid_run() {
    for enforced in [
        None,
        Some((Dm { account: 9, ..DM }, SIX)),
        Some((
            DM,
            Action::Test {
                cases: &[1, 2, 3, 4, 5, 6],
                usd: 61,
            },
        )),
    ] {
        let mut watch = Watch::default();
        let unavailable = Request { enforced, ..TESTS };
        let held = watch.offer(unavailable, 1, 0).unwrap();
        assert_eq!(watch.cards[held].state, State::Manual);
        assert!(!watch.cards[held].render(1).contains('$'));
        assert!(watch.click(held, DM, unavailable, 1, true).is_none());
        let active = watch.offer(TESTS, 2, 2).unwrap();
        assert!(watch.click(active, DM, unavailable, 3, true).is_none());
        assert_eq!(watch.cards[active].state, State::Superseded);
    }
}
