# An OpenRouter provider

## Summary

Muse Ember 1.1 is on OpenRouter (`meta/muse-ember-1.1:free`, paid
`meta/muse-ember-1.1` to follow) but not on Zen or Go. A
`[models.*]` entry reaches it on the chat wire, where ilar drops the
encrypted `reasoning_details` and the commentary phase. OpenRouter's
`/responses` endpoint serves Ember with both (probed 2026-12-09:
encrypted reasoning, `phase: "commentary"`, replay round answers,
372 of 609 input tokens cached).

## Requirements

- `[providers.openrouter]` with `api_key` (env `ILAR_OPENROUTER_API_KEY`)
  and `base_url` (default `https://openrouter.ai/api/v1`); rows are
  `openrouter/<vendor>/<id>`.
- Requests go on the Responses wire, stateless: `store: false` and
  `include: ["reasoning.encrypted_content"]`, so reasoning items replay.
- A catalog row for Muse Ember 1.1 Free with its ladder, phase flag,
  limits and price.

## Acceptance Criteria

- Unit tests: the request body is stateless and asks for encrypted
  reasoning; the row resolves to the provider and its effort body.
- A live ilar turn with tool calls on `openrouter/meta/muse-ember-1.1:free`
  completes, with reasoning items replayed.

## Notes

- Chat-wire `reasoning_details` replay is not needed while every row
  is on `/responses`.
