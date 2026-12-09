# Messages show when they were sent

## Summary

The transcript shows how long a turn worked (its footer) but not when
each message came. A user message and each agent reply should carry a
time, so the gaps between them read off the screen.

## Requirements

- `you` and `ilar` entries in the TUI transcript show their time,
  muted and right-aligned on their first row: `10:09:41` today,
  `Dec 8 10:09:41` on another day.
- Live entries are stamped as they arrive; restored sessions use the
  session events' `ts`.
- The first paragraph wraps narrower to make room; other rows keep
  their width and gutter.

## Acceptance Criteria

- Render tests: a stamped user and agent entry show the time on the
  first row, inside the width; an unstamped entry renders as before.
- A restored session shows the stamps from its events.

## Notes

- The remote PWA transcript is out of scope.
