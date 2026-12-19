//! Only these local observations may cross the manager diagnostics boundary.
use crate::providers::codex_proof;
use serde_json::Value;
use std::{fmt, io};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ManagerHold {
    GuardLoading,
    GuardRecovering,
    HeartbeatExpired,
    BrokerUnavailable,
    NativeIdentityMismatch,
    Revoked,
    DirectInput,
    ToolClosurePending,
    OutcomePending,
    LedgerUnverified,
    ComposerBlocked,
}

impl ManagerHold {
    pub(crate) const CODE: &str = "claude_manager_hold";

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::GuardLoading => "guard_loading",
            Self::GuardRecovering => "guard_recovering",
            Self::HeartbeatExpired => "heartbeat_expired",
            Self::BrokerUnavailable => "broker_unavailable",
            Self::NativeIdentityMismatch => "native_identity_mismatch",
            Self::Revoked => "revoked",
            Self::DirectInput => "direct_input",
            Self::ToolClosurePending => "tool_closure_pending",
            Self::OutcomePending => "outcome_pending",
            Self::LedgerUnverified => "ledger_unverified",
            Self::ComposerBlocked => "composer_blocked",
        }
    }

    pub(crate) fn from_error(error: &io::Error) -> Option<Self> {
        if crate::ipc::refused_with(error, crate::shim::manager_terminal::UNRESOLVED) {
            return Some(Self::DirectInput);
        }
        error.get_ref()?.downcast_ref::<Self>().copied()
    }

    pub(crate) fn decode(reply: &Value) -> Self {
        serde_json::from_value(reply["claude_hold"].clone()).unwrap_or(Self::LedgerUnverified)
    }

    pub(crate) fn observed(evidence: &Value) -> Option<Self> {
        if evidence["externally_steered"] == true {
            Some(Self::DirectInput)
        } else if codex_proof::claude::open_call(evidence) {
            Some(Self::ToolClosurePending)
        } else if codex_proof::completion_pending(evidence) {
            Some(Self::OutcomePending)
        } else if evidence["thread_state"] == "unknown" && evidence["observed_turn"] == false {
            Some(Self::GuardLoading)
        } else if evidence["thread_state"] == "idle" && evidence["owned_ingress_ready"] != true {
            Some(Self::ComposerBlocked)
        } else {
            None
        }
    }
}

impl fmt::Display for ManagerHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::GuardLoading => "Claude is waiting for native input and tool registration",
            Self::GuardRecovering => {
                "Claude native input is waiting for fresh sender and guard proof"
            }
            Self::HeartbeatExpired => "Claude native input heartbeat expired",
            Self::BrokerUnavailable => "Claude manager broker is unavailable",
            Self::NativeIdentityMismatch => "Claude native session identity does not match",
            Self::Revoked => "Claude native input is retired",
            Self::DirectInput => "Claude received direct terminal input",
            Self::ToolClosurePending => {
                "Claude has an open tool call without its completion receipt"
            }
            Self::OutcomePending => "Claude has not confirmed the outcome of its latest turn",
            Self::LedgerUnverified => "Claude manager evidence could not be verified",
            Self::ComposerBlocked => "Claude has an attached terminal, a draft or a native dialog",
        })
    }
}

impl std::error::Error for ManagerHold {}

#[test]
fn readiness_is_diagnostic_and_a_running_turn_alone_is_not_a_hold() {
    use serde_json::json;
    let mut snapshot = json!({"thread_state":"active","current":"turn","calls":{}});
    assert_eq!(ManagerHold::observed(&snapshot), None);
    snapshot["calls"]["call"] = json!({"turn":"turn","closed":false});
    assert_eq!(ManagerHold::observed(&snapshot), None);
    snapshot["calls"]["call"]["arguments_hash"] = json!("digest");
    assert_eq!(
        ManagerHold::observed(&snapshot),
        Some(ManagerHold::ToolClosurePending)
    );
    snapshot["calls"]["call"]["closed"] = json!(true);
    snapshot["thread_state"] = json!("idle");
    assert_eq!(
        ManagerHold::observed(&snapshot),
        Some(ManagerHold::ComposerBlocked)
    );
    snapshot["owned_ingress_ready"] = json!(true);
    assert_eq!(ManagerHold::observed(&snapshot), None);
    snapshot["externally_steered"] = json!(true);
    assert_eq!(
        ManagerHold::observed(&snapshot),
        Some(ManagerHold::DirectInput)
    );
    for hold in [
        ManagerHold::GuardLoading,
        ManagerHold::GuardRecovering,
        ManagerHold::HeartbeatExpired,
        ManagerHold::BrokerUnavailable,
        ManagerHold::NativeIdentityMismatch,
        ManagerHold::Revoked,
        ManagerHold::DirectInput,
        ManagerHold::ToolClosurePending,
        ManagerHold::OutcomePending,
        ManagerHold::LedgerUnverified,
        ManagerHold::ComposerBlocked,
    ] {
        assert_eq!(json!(hold), hold.as_str());
        assert_eq!(
            ManagerHold::decode(&json!({"claude_hold":hold.as_str()})),
            hold
        );
    }
}
