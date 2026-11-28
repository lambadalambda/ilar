# Set subagent models from a gateway chat

## Summary

Expose the session's subagent model policy in Delta Chat through the gateway command parser.

## Acceptance criteria

- A chat can inspect its policy, set an explicit list of configured models, allow no models, or go back to the parent model.
- The policy is saved in the session, survives a gateway restart, and does not change another chat's policy.
- A change requested during a turn does not change that turn's permissions.
