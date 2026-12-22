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

All of the tests above pass. The full workspace run passed 776 tests with 0 failures and 39 ignored. The ignored tests need installed providers or an isolated host.

## Login probe

The dispatcher's failover check runs `claude auth status`. Claude Code 2.1.355, in an empty home, exits 1 with no settings and 0 when `settings.json` holds a base URL and bearer token. The check therefore treats a gateway host as logged in. It does not prove that the gateway accepts the token.

## Not tested

- A live Discord dispatcher through a real gateway, including a token the gateway rejects.
- The doctor's new account check against a real home. It calls the tested account function.
- A process environment override. The refusal is existing code, and setting variables inside the parallel test process is unsafe.
