# ADR-042: A Claude dispatcher may use an enrolled gateway

- Status: Accepted
- Date: 2026-12-22
- Decider: owner

## Context

A Claude dispatcher (the Discord manager) accepted only a native OAuth login. On an unattended host that login expires, and the dispatcher then stops answering until someone signs in again. Ordinary and scheduled Claude sessions already accept a bearer token and base URL from `~/.claude/settings.json`, so a host can run them through a subscription gateway. The dispatcher refused that same route.

A dispatcher acts on messages from Discord, so the place its prompts and credentials go must stay an operator decision. Accepting whatever URL the settings file holds would let any edit of that file redirect it.

## Decision

- The operator enrolls the gateway URL in the connector: `swarm discord connect --manager-gateway URL`. `none` removes it. The URL must be plain HTTPS: a DNS name or IPv4 address, an optional valid port and a simple path, with no userinfo, query or fragment. The token is never given to Swarm.
- With a gateway enrolled, a Claude manager requires all of the following. `ANTHROPIC_BASE_URL` in `~/.claude/settings.json` equals the enrolled URL. `ANTHROPIC_AUTH_TOKEN` is set in the same file and has no spaces or control characters. The file is private to its owner (mode 0600). The settings are read once, so the check, the mode and the account fingerprint always describe the same file. No other credential, endpoint, provider, proxy or trust-store setting is beside them, including other `ANTHROPIC_*` keys. Project and managed settings may not change trust stores either. Other Claude sessions keep their existing project rule.
- Without an enrolled gateway the rule is unchanged: native OAuth only. With one, OAuth is refused, so a lost settings file cannot silently move the dispatcher to another account.
- Overrides in the process or launch environment, API keys, credential helpers and the Bedrock, Vertex and other gateway variables stay refused in both cases.
- The manager account identity is a hash that covers the URL and the token's fingerprint. Every existing custody check (launch, exec, input, resume, enrolled worker sends) recomputes it against the enrolled URL.
- When Claude ends a turn with `authentication_failed`, the requester gets one durable notice in the thread, unless the turn already published something. A worker may have started before the failure, and a dispatcher with VM access can start one outside Swarm's action record. The notice therefore asks for a status update before resending. The message is not replayed, and no fallback provider is started.
- The discussion reports `authentication_failed` in status and doctor until Claude ends a turn with an answer. Another failure, an unfinished result, a retirement or a restart does not clear it. A failure seen after its input retired still sets it. This covers the native login as well.
- `swarm discord doctor` now runs the account check for a Claude manager, so it reports a refused login or gateway instead of "qualified".

## Consequences

- Changing the route or the token is an account change. A parked conversation from the previous account cannot be resumed. Its next message is refused once by the supervisor, then starts a fresh conversation with a note naming the old one.
- A dispatcher that is still running when the settings change is held, as for any settings change today. It can no longer park. Stop it with `swarm kill`; its successor then starts fresh. Renewing the native login for the same account changes no settings and needs no stop.
- A private voice discussion that already holds a conversation refuses to switch accounts, as before. It stays refused after the switch or a token rotation, and this change adds no way to restart it.
- The connector must be disconnected before enrollment, because `connect` refuses a place whose bridge socket exists.
- Versions before this one refuse a connector config that contains `manager_gateway`. Removing it is necessary for a rollback but does not make one possible: activation refuses to return to an older version once the newer one has written state, unless that version is a qualified rollback source. Older connectors also reject a discussion ledger that still holds an `authentication` notice.
- Codex dispatchers are not covered. They still require the ChatGPT login in `~/.codex/auth.json`. They would need an equivalent enrolled `model_providers` route in `config.toml` and custody of its token.
- Evidence: [manager gateway credentials](../verification/manager-gateway-credentials.md).
