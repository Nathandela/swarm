# Manager gateway credentials

Decision: [ADR-042](../adr/ADR-042-manager-gateway-credentials.md). Linux x86-64, 2026-12-22. Fixture homes and tokens only. No real gateway was called.

```sh
cargo test --workspace --no-fail-fast
```

## Red

The tests were written against stubs: `gateway_url` returned false, and `manager_account` ignored the enrolled gateway.

| Test | Failure |
|---|---|
| `a_manager_uses_only_its_enrolled_gateway_from_private_settings` | `Claude manager requires qualified native OAuth account custody` |
| `a_changed_gateway_token_or_login_is_another_manager_account` | the same refusal |
| `a_gateway_is_one_plain_https_endpoint` | the valid URL was refused |
| `a_manager_gateway_is_an_https_route_of_a_managed_place` | `malformed config` |
| `connect_accepts_only_an_https_manager_gateway` | `unknown option` |

`a_claude_park_from_the_oauth_login_never_resumes_under_the_gateway` was added with the implementation and has no red run. It records behavior the resume check already had: a conversation parked under OAuth is refused once the settings hold a gateway. The existing `a_refused_resume_reconstructs_once_then_waits_out_the_backoff` covers what follows, a fresh launch under a new operation.

## Green

All of the tests above pass. The full workspace run, including the review follow-up below, passed 784 tests with 0 failures and 39 ignored. The ignored tests need installed providers or an isolated host.

## Login probe

The dispatcher's failover check runs `claude auth status`. Claude Code 2.1.355, in an empty home, exits 1 with no settings and 0 when `settings.json` holds a base URL and bearer token. The check therefore treats a gateway host as logged in. It does not prove that the gateway accepts the token.

## Review follow-up

An independent static review found gaps. Each was confirmed in the code, then given a test that failed first.

| Test | Red result |
|---|---|
| `a_settings_swap_never_yields_another_routes_account` | 1 of 4000 reads during atomic swaps validated one file and hashed another |
| `a_gateway_manager_refuses_project_trust_stores` | `NODE_EXTRA_CA_CERTS` in project settings was accepted |
| `a_worker_send_requires_the_enrolled_gateway_and_home` | a different `claude_home` or `claude_gateway` was accepted |
| `renewal_preserves_the_exact_launch_and_late_receipt_but_never_rearms` (added assertion) | the VM scope check accepted a withdrawn gateway |
| `a_gateway_is_one_plain_https_endpoint` (added cases) | `https://gateway.example:` was accepted |
| `a_manager_uses_only_its_enrolled_gateway_from_private_settings` (added cases) | a whitespace token was accepted |
| `claude_authentication_fails_only_on_its_observed_closed_turn` | failed against a stub returning false |
| `a_failed_login_is_told_in_the_thread_after_its_turn_settled` | `unknown dispatcher notice` |
| `a_failed_login_is_a_doctor_warning_with_its_fix` | generic advice about a local draft |
| `a_rejected_gateway_token_is_told_to_the_requester_and_the_operator` | no post: the original silent outage |

The swap test is a race, so its red result is probabilistic. The fixed code opens the settings once, so it cannot fail that way.

`an_oauth_park_starts_fresh_under_the_gateway_and_replies` passed before these changes. A parked OAuth conversation receives a message, its resume is refused once, a fresh dispatcher launches and its first reply is posted. The real connector code runs. The supervisor, Claude and Discord are fixtures; the refusal compares account identities from the real account check.

## Rejected token, real Claude Code

Claude Code 2.1.355 ran in an empty home against a loopback server that rejects every request.

| Response | Hook | Time |
|---|---|---|
| 403 | `StopFailure`, `authentication_failed` | under 60 s |
| 401 | `StopFailure`, `authentication_failed` | 2 min 53 s, after 11 requests |

## Not tested

- A live Discord dispatcher through a real gateway.
- One unbroken path from a rejected request through the native hook, shim and supervisor to a Discord notice. Each part is tested separately.
- The hook an expired native OAuth login produces. The notice depends on it being `authentication_failed`.
- `swarm discord disconnect` followed by enrollment on an installed service. The steps come from the code.
- The doctor's new account check against a real home. It calls the tested account function.
- A process environment override. The refusal is existing code, and setting variables inside the parallel test process is unsafe.
