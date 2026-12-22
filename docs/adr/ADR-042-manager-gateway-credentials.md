# ADR-042: A Claude dispatcher may use an enrolled gateway

- Status: Proposed
- Date: 2026-12-22
- Decider: owner

## Context

A Claude dispatcher (the Discord manager) accepted only a native OAuth login. On an unattended host that login expires, and the dispatcher then stops answering until someone signs in again. Ordinary and scheduled Claude sessions already accept a bearer token and base URL from `~/.claude/settings.json`, so a host can run them through a subscription gateway. The dispatcher refused that same route.

A dispatcher acts on messages from Discord, so the place its prompts and credentials go must stay an operator decision. Accepting whatever URL the settings file holds would let any edit of that file redirect it.

## Decision

- The operator enrolls the gateway URL in the connector: `swarm discord connect --manager-gateway URL`. `none` removes it. The URL must be plain HTTPS with no userinfo, query or fragment. The token is never given to Swarm.
- With a gateway enrolled, a Claude manager requires all of the following. `ANTHROPIC_BASE_URL` in `~/.claude/settings.json` equals the enrolled URL. `ANTHROPIC_AUTH_TOKEN` is set in the same file. The file is private to its owner (mode 0600). No other credential, endpoint, provider, proxy or trust-store setting is beside them, including other `ANTHROPIC_*` keys.
- Without an enrolled gateway the rule is unchanged: native OAuth only. With one, OAuth is refused, so a lost settings file cannot silently move the dispatcher to another account.
- Overrides in the process or launch environment, API keys, credential helpers and the Bedrock, Vertex and other gateway variables stay refused in both cases.
- The manager account identity is a hash that covers the URL and the token's fingerprint. Every existing custody check (launch, exec, input, resume, enrolled worker sends) recomputes it against the enrolled URL.
- `swarm discord doctor` now runs the account check for a Claude manager, so it reports a refused login or gateway instead of "qualified".

## Consequences

- Changing the route or the token is an account change. A parked conversation from the previous account cannot be resumed. Its next message is refused once by the supervisor, then starts a fresh conversation with a note naming the old one.
- A dispatcher that is still running when the settings change is held, as for any settings change today. Let it park, or stop it with `swarm kill`; its successor then starts fresh.
- A private voice discussion that already holds a conversation refuses to switch accounts, as before. It stays refused after the switch or a token rotation, and this change adds no way to restart it.
- Versions before this one refuse a connector config that contains `manager_gateway`. Run `connect --manager-gateway none` before a rollback.
- Codex dispatchers are not covered. They still require the ChatGPT login in `~/.codex/auth.json`. They would need an equivalent enrolled `model_providers` route in `config.toml` and custody of its token.
- Evidence: [manager gateway credentials](../verification/manager-gateway-credentials.md).
