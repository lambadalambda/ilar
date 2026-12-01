# Let gateway agents update their Delta Chat profile

## Summary

A gateway agent can update the Delta Chat account's display name, bio, and avatar without a restart.

## Acceptance Criteria

- The tool is opt-in, honors gateway tool policy, and is available only in allowed private Delta Chat chats, not groups or scheduled turns.
- The agent can change one or more fields without changing fields it omits. An avatar can be set from an image in the gateway workspace or removed.
- Tests cover the tool's scope and the profile updates sent to Delta Chat.
