# ADR-039: Optional Discord notices for scheduled run results

## Status

Proposed; pending independent review.

## Date

2026-11-30

## Context

A scheduled run records its result only in the schedule store. Since v0.29.24 a scheduled worker cannot message a dispatcher, and Swarm has no way to tell a team channel that a nightly job finished, failed or never started. On tf_claudio the nightly job finished on some nights and was blocked on others between 25 and 29 November, with no Discord trace either way.

## Decision

1. A job opts in with `discord_installation` and `discord_channel` in its specification; both are required together. Each occurrence keeps the specification it was claimed with, so saving the target never notifies earlier runs. Unset fields leave the occurrence request hash unchanged.
2. Only the teammate-mode Discord connector whose installation ID matches posts. Every 30 seconds it reads the schedule store without writing, through a query limited to outcomes from the last 24 hours. Personal mode never posts.
3. Targets are limited to text or announcement channels of the connector's configured guilds. The connector never reads the target channel; ingress scope is unchanged.
4. Notices cover Ready, Incomplete, Exhausted, Blocked and Missed outcomes. Attention is excluded because it can recover to Ready. A Ready notice carries the worker's completion summary and web links. Other outcomes use fixed text and never relay scheduler detail or worker errors. Every notice fits 2000 UTF-16 units, keeps its run ID, due time and history-command footer, and disables mentions.
5. The connector's ledger fixes body and nonce when an outcome is first seen and records each attempt before calling Discord. The nonce window opens after the target check and is re-checked against a fresh clock just before each post. An unconfirmed post is retried only with the same nonce inside that window; past it the notice is held without posting. A refused first post (429 or another 4xx) proves non-delivery: a rate limit is retried later and other refusals fail. After an unconfirmed post, a refused retry or a refused or changed target holds the notice, because it proves nothing about the first post. The connector never reads channel history. Held, failed and expired notices appear in `swarm discord status`.
6. Staleness is anchored to the run's outcome time. An outcome first seen more than 24 hours late is never posted, and an undelivered notice expires 24 hours after its outcome. Each poll also advances every unsettled ledger entry on its own, so a notice started before downtime still ends held or expired after the scheduler query stops returning its run.

## Consequences

A held notice needs an operator to check the channel. The schedule daemon and its completion contract are unchanged.
