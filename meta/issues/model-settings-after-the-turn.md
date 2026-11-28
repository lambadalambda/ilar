# Change model settings during a turn

## Summary

The terminal model picker is unavailable during a turn. Let the user select a model or change the session's permitted subagent models without stopping the current turn.

## Acceptance Criteria

- The picker opens during a turn and accepts model, reasoning, and subagent permission changes.
- Pending permission changes are visible when the picker is reopened, and can be edited or reset.
- Changes are saved after the session writer is released, before queued work starts. The running turn keeps its settings.

## Notes

- Follow-up: a queued phone photo can be checked against a different model from the one that eventually sends it. Check photo support when the queued prompt starts.
