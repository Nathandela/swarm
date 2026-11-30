# ADR-039: Optional Discord notices for scheduled run results

## Status

Proposed; pending independent review.

## Date

2026-11-30

## Context

A scheduled run records its result only in the schedule store. Since v0.29.24 a scheduled worker cannot message a dispatcher, and Swarm has no way to tell a team channel that a nightly job finished, failed or never started. On tf_claudio the nightly job finished on some nights and was blocked on others between 25 and 29 November, with no Discord trace either way.

## Decision

1. A job opts in with an optional `discord_channel` (a channel ID) in its specification. Each occurrence keeps the specification it was claimed with, so saving the field never notifies earlier runs. An unset field leaves the occurrence request hash unchanged.
2. The teammate-mode Discord connector on the same host reads the schedule store read-only every 30 seconds and posts one notice per occurrence and terminal state. Personal mode never posts.
3. Targets are limited to text or announcement channels of the connector's configured guilds. The connector does not read the target channel; ingress scope is unchanged.
4. A notice carries the job name, the worker's completion summary and web links for a Ready run, or the state and Swarm's detail line otherwise, plus run ID and due time. Mentions are disabled.
5. The connector store fixes the body and a nonce before the first post and records the attempt before calling Discord. After any earlier attempt it searches the channel's history since preparation for the exact body from the bot before posting again with the same nonce. Undelivered notices are dropped after 24 hours.

## Consequences

Two teammate connectors on one host in the same guild would each post. A human deleting a notice before a lost-response retry can cause one repost. The schedule daemon and its completion contract are unchanged.
