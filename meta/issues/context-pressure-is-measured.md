# Context pressure is measured

## Summary

"Agent Harnesses Need Their eBPF" (UT InfraAI, 2026-12-01) reports that
a harness under context pressure fails by compaction thrashing, and
that three cheap rules fix most of it: cap how much of a tool output
enters the context (full copy on disk), require the context to grow
before the next compaction, and hold the first stop for a self-check.
ilar spills bash and grep output at 30 KiB, but `read` admits up to
256 KiB, compaction has no growth rule and no thrash breaker. Measure
before changing anything.

## Requirements

- `compaction.max_context`: compact against this many tokens when the
  model's window is larger. Useful by itself on 1M-window models, and
  the switch the evaluation needs.
- A rig under `experiments/context-pressure/`: generated audit task
  (dossiers, fields to extract), exact scoring, one run = one podman
  container on tenco with its own config and state dir.
- Arms: ilar as is; `read` capped to the free window; cap plus a
  growth rule. Candidate changes stay on the branch until the numbers
  support them.
- Model: `opencode-go/deepseek-v4.1-flash`.

## Acceptance Criteria

- A table in DEVLOG.md: score, compactions, tokens and cost per arm,
  with the number of runs.

## Outcome (2026-12-03)

`compaction.max_context` and the rig are in. The baseline is at the
ceiling on both tasks (audit 112/112 down to a 20K window, build 87–90
of 90 down to 32K), so the candidate arms were not built; numbers are
in DEVLOG.md. The runs found that the compaction request did not retry
a 429; it now uses the step loop's retry budgets. Untested: the 256 KiB
`read` cap, because the model did not read whole files. A weaker model
is the next thing to try if this is taken further. Closed 2026-12-03
with the baseline table as the result.

## Notes

- Stop-hold needs coding tasks with hidden tests; a second experiment
  if the first rig is useful.
