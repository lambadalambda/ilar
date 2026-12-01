# ilar-gateway

ilar as an always-on assistant: a process that listens on messaging
channels, runs each chat as its own ilar session on the library
runtime, and sends the answer back.

```sh
ilar-gateway                       # listen on the configured channels (also: ilar-gateway run)
ilar-gateway notify "build green"  # a message from a script, to the last private chat
ilar-gateway notify --to deltachat:12 --source ci "…"
ilar-gateway invite                # the Delta Chat invite link to add the bot with
ilar-gateway prompt                # what a private chat's model gets: prompt, tools, schemas; --group for a room
```

## Running it

`ilar-gateway` runs in the foreground and logs to stderr; Ctrl-C stops
it. A turn in flight is cancelled, not finished: a chat's turn is told
"Aborted: the gateway is restarting; send that again.", and the prompt
is not re-run when the gateway comes back — whether it still matters
is the person's call. A scheduled turn caught by the stop only says so
in the log, as it says everything. A subagent's report caught by the
stop is not lost: it waits in the outbox and the next start delivers
it.

`scripts/install.sh` installs it next to `ilar`. On a systemd machine
run it as a user service, from `scripts/ilar-gateway.service`:

```sh
cp scripts/ilar-gateway.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now ilar-gateway
loginctl enable-linger "$USER"      # keep it up when you are logged out
journalctl --user -u ilar-gateway -f
```

It restarts on failure. After editing `ilar.toml` or `SOUL.md`,
`systemctl --user restart ilar-gateway`: configuration is read at
start, and a chat's prompt when its session opens. The last private
chat is told on the way (never a room): "⏹ ilar-gateway stopping", then
"▶ ilar-gateway 0.3.0 (f3cd7a7) started · default model …" with the commit
the binary was built from, so a deploy is visible where you are
looking. `gateway.announce = false` keeps it quiet. Delta Chat's
account survives restarts; the invite is logged at each start and
printed by `ilar-gateway invite`.

## Configuration

Both tables live in the user's `ilar.toml` only; a project file that
declares them is warned about and ignored.

| Key | Default | Meaning |
|---|---|---|
| `gateway.home` | `<state dir>/gateway` | The assistant's home; see below. |
| `gateway.agent` | the core's default | The agent every chat runs as. |
| `gateway.model` | `general.model` | `provider/model` a fresh chat starts on, unless `/model … --save` saved one. |
| `gateway.workspace` | `<home>/workspace` | Where the assistant's sessions work. |
| `gateway.notify_interval_secs` | `60` | One inbox message per source per interval. |
| `gateway.tools.allow` | all | Only these tools. |
| `gateway.tools.deny` | `[]` | Never these. |
| `gateway.tools.safe_mode` | `false` | Also deny `bash`, `write`, `edit`, `service`, `image_gen`, `sudo`, `deltachat_profile`. |
| `gateway.heartbeat.every_secs` | `0` (off) | A periodic turn on each listed chat. |
| `gateway.heartbeat.prompt` | a short "anything to say?" | What the heartbeat turn is asked. |
| `gateway.heartbeat.chats` | `[]` | Session keys to beat on, e.g. `deltachat:12`. |
| `gateway.scheduler_tick_secs` | `30` | How often due jobs and heartbeats are looked for. |
| `gateway.memory.enabled` | `true` | Core memory in the prompt, the archive behind the tools, a daily note at each compaction. |
| `gateway.memory.recall` | `false` | Each prompt surfaces the notes a selector model picks for it, after the message; see [sessions](sessions.md#memory-that-outlives-a-session). The selector is `gateway.memory.recall_model`. |
| `gateway.memory.recall_model` | `"openai/gpt-6-luna"` | The selector's model, which needs its provider on the box (a ChatGPT login for the default; without it, recall stays silent), or `"main"` for the chat's own model. |
| `gateway.memory.index` | `true` | A chat opens with the newest notes' index lines beside the core. |
| `gateway.review.enabled` | `true` | The review after a turn; see below. |
| `gateway.review.min_tool_calls` | `5` | An episode with fewer, and no error, is not reviewed. |
| `gateway.review.after_idle_secs` | just before the cache closes | Quiet time before the review runs. |
| `gateway.review.approval` | `false` | Stage the review's writes for `/approve`. |
| `gateway.weekly.enabled` | `true` | The weekly review of memory and skills; see below. |
| `gateway.weekly.cron` | `0 4 * * 1` | When it runs, UTC. |
| `gateway.weekly.stale_after_days` | `30` | A skill unused this long is named stale to the review. |
| `gateway.weekly.archive_after_days` | `90` | Unused this long, it is moved to `skills/.archive/`. |
| `gateway.status` | `true` | A status line in the chat while a turn runs. |
| `gateway.status_interval_secs` | `4` | The least time between two edits of it. |
| `gateway.send_retry_secs` | `2` | Between two tries at a send the channel refused; four tries, then the chat and the model are told. |
| `gateway.announce` | `true` | A line to the last private chat when the gateway starts and stops. |
| `channels.deltachat.*` | — | The Delta Chat adapter; see below. |
| `channels.telegram.*` | — | The Telegram adapter; see below. |

### Telegram

The adapter talks to the Bot API directly and polls it: no bridge, no
webhook, no port open, so a bot behind NAT works the same as one on a
public box. Make the bot with BotFather and put its token here.

| Key | Default | Meaning |
|---|---|---|
| `token` | — | The bot token from BotFather. |
| `allow_from` | `[]` | Who may talk: numeric user ids, or usernames with or without the `@`. Ids are the safer form — a username can be given up and taken by someone else. A stranger gets no turn and no reply. |
| `allow_anyone` | `false` | Talk to whoever writes. Without it an empty `allow_from` refuses to start. |
| `ack_reaction` | — | An emoji to react with on receipt; Telegram takes only the ones on its own list. |
| `media_dir` | `<home>/telegram` | Where attachments are fetched to. |
| `group_mention_only` | `true` | In a group, answer only what is said to the bot: a mention anywhere in the message, a reply to one of its messages, or a command. `false` answers everything a group says. |

**Finding your id.** A stranger is never answered, not even `/whoami`,
so start from your username: set `allow_from = ["@yourname"]`, restart,
send the bot `/whoami`, and replace the username with the numeric id it
reports. A message from someone not on the list is logged as
`telegram: ignoring <id> (@name)`, which is the other place an id shows.

**In a group.** Add the bot to the group. Privacy mode can stay on:
Telegram still hands the bot commands, mentions and replies to its
messages, which is all it answers. Turn it off (`/setprivacy` →
Disable) only with `group_mention_only = false`. The bot does not read
the rest of the thread; a mention that replies to someone else carries
that message as `(replying to Name: "…")`. A message reaches the model
as `Name: text` so it can tell who is asking, and the mention is taken
out of the text wherever it sat. A sticker, a location, a contact or a
poll reaches it as a line saying so; an edited message does not reach
it at all. Allowlisting still applies per sender: a group
member who is not in `allow_from` is ignored even when they mention
the bot. A group is a room to the gateway — it gets no core memory
and cannot reach the memory files or the session store. Nor can its
members reach past it: `/pending`, `/approve`, `/reject`, `/restart`,
`/unlock`, `/password`, `/model … --save` and `/grant always` answer "works only in a
private chat with me" there (a message carrying a password is still
deleted), and Telegram offers a group a menu without them.

The gateway registers its commands with Telegram at every start, so
typing `/` offers them with a line each and the Menu button lists
them. A grant ask carries its four answers as buttons under it, and a
staged memory carries *Remember* and *Drop*; a tap is handled exactly
as the typed command from the person who tapped, the allowlist
included, and the keyboard comes off the message once it has been
answered. Replies are plain text in pieces of up to 4000 characters,
under Telegram's 4096-character cap, split at line breaks; pictures go as photos, other files as documents,
with a short text as the first one's caption. A photo, document, voice
note, audio or video the person sends is fetched and handed to the
turn as a file. In a group, the bot sees only commands and mentions
unless privacy mode is turned off in BotFather; `/new@yourbot` and
`@yourbot hello` are read as `/new` and `hello`.

### Delta Chat

The adapter spawns `deltachat-rpc-server` (`pipx install
deltachat-rpc-server` — a plain `pip install` is refused on current
Debian and Ubuntu — or any build on PATH, or `rpc_server`) and speaks its JSON-RPC
over stdio; no bridge, no Python at run time.

| Key | Default | Meaning |
|---|---|---|
| `rpc_server` | `deltachat-rpc-server` on PATH | The server binary. |
| `accounts_dir` | `<home>/deltachat` | Where the account lives. |
| `setup_qr` | — | A `DCACCOUNT:` QR for a fresh chatmail identity (e.g. `DCACCOUNT:https://nine.testrun.org/new`). |
| `addr`, `password` | — | An existing address instead of the QR. |
| `display_name` | — | The display name to set whenever the adapter starts. |
| `allow_profile_updates` | `false` | Give the agent the `deltachat_profile` tool in private chats with contacts in `allow_from`. |
| `allow_from` | `[]` | Addresses allowed to talk. A stranger gets no turn and no reply. |
| `allow_anyone` | `false` | Talk to whoever writes. Without it an empty `allow_from` refuses to start. |
| `ack_reaction` | — | An emoji to react with on receipt. |

To let the agent edit its profile, set `allow_profile_updates = true`
with a nonempty `allow_from`, then restart the gateway. From a private
Delta Chat conversation, ask the agent to change its display name, bio,
or avatar. For an avatar, give the agent the path to a PNG or JPEG in
the gateway workspace. You can also ask it to remove the avatar or clear
the bio. Any field you omit stays as it is.

The profile belongs to the account, so a change affects all its chats.
Groups, script notifications, and scheduled turns cannot use the tool.
If you set `display_name`
in `ilar.toml`, that name takes effect again on restart. Omit it to keep
the name the agent sets.

A `.xdc` attachment — a zip with an `index.html` and a `manifest.toml`
— is sent as a webxdc app, which opens inside the chat; the model is
told so, and can build one with its ordinary tools.

The account is configured on first start and reused after. The
adapter ignores its own messages, info messages and other bots,
accepts a contact request from an allowed address, flags group chats,
and hands attachments to the turn as files. A Delta Chat group has no
mention rule: the bot answers every message an allowed member sends
there. Replies go out as text, or
as a file message per attachment with a short text as the first one's
caption.

## How a message becomes a turn

`<channel>:<chat id>` is a session key. The first message on a key
creates a session; every later one resumes it, through
`<home>/routes.json`, which also records the last active
chat and which chats are groups. A chat's runtime stays open between
turns, so its background subagents keep running, and their completions
come back to the chat as follow-up turns exactly as they would reach a
TUI: as a prompt, retired from the outbox once the log holds it. A
session open in a TUI refuses the gateway's turn and the chat is told
so. A follow-up turn that ends with no message and no text says
nothing: a finished job often needs no words, and the person did not
ask anything. A turn the person started still gets "The model ended
its turn without a reply" rather than silence.

Turns on one chat are serialized; different chats run at once. Image
attachments are handed to the model the way `read` attaches them.

A message that arrives while the chat's turn is running does not wait
for it: it steers, as typing into the TUI mid-turn does. The loop
reads it at its next step boundary, the status line says "steered: …"
when the model has it — and with no line up, because the status is off
or a reply already took it down, the chat gets one short line saying
the message went into the running turn, so a folded-in correction is
never mistaken for a dropped message. One reply covers both; a message
arriving as the model stops reopens the turn rather than stranding
it. A slash command is still answered at once. Should the turn end
without reading it because it failed, the message runs as a turn of
its own afterwards; if the gateway was stopping, it is logged as
undelivered.

## Watching a turn

While a turn runs for a chat, the bot posts "working…" and edits that
line as things move: "thinking — <topic>" from the reasoning summary,
"running bash: <command>", "delegating to explore: …", "writing…".
There is one line per chat. A turn claims it once it holds the chat's
seat, so a turn that had to wait — a subagent's report arriving while
the person's turn runs — gets a line of its own rather than writing to
one that is already gone; a line that is somehow still up is shared,
never replaced, and only the turn that put it up takes it down. It is
deleted the moment that chat's own reply goes out, or when the turn
ends without one; a message from somewhere else — a scheduled job's, a
command's reply, a 🔑 grant ask — leaves it standing, since the person
is still waiting for the turn itself. On Delta Chat
every edit and the deletion are messages on the wire, so edits are
spaced by `status_interval_secs`. Background turns, cron and
heartbeat, show nothing.

## Commands

A message that is a slash command is answered by the gateway itself:

| | |
|---|---|
| `/new` | A fresh session for this chat, on the default for new chats. A turn running here is cancelled first: the old conversation closes out with its own lines ("Aborted.", and "That ask is over" for a secret ask that was standing), and nothing of it — no answer, no failure, no verdict — arrives after that. A turn queued behind it, such as a subagent's report, is dropped to the log. The old session stays on disk; memory stays. |
| `/model` | The current model, then the models this configuration can reach by provider. |
| `/model <provider/model>` | Switch this chat. Recorded at once when the chat is idle, or as the running turn ends; the reply says which. The switch is the session's and outlives a restart; a session whose model is no longer configured cannot be resumed, and the chat starts over on the default. |
| `/model <provider/model> --save`, `/model --save` | Also make it, or the chat's current model, the default for new chats: kept as `<home>/model`, above `gateway.model`. |
| `/subagent_models` | Show the models subagents can use in this session. By default, they can use only their parent's model. |
| `/subagent_models <provider/model> …` | Replace the allowed list for this session. Use `/model` to find model IDs. If you want the chat's own model to stay allowed, include it in the list. |
| `/subagent_models --parent`, `/subagent_models --none` | Restore parent-model-only access, or allow no models. Changes made during a turn take effect after it ends. The policy survives a restart, but `/new` starts a session with the default policy. |
| `/pending` | What the review staged, when approval is on. |
| `/approve <id\|all>`, `/reject <id\|all>` | Decide on it. Bare, they list what is staged and ask which: on Telegram one tap sends the bare word. |
| `/abort` (or `/stop`) | Cancel the turn running on this chat and the background tasks and jobs it started, which otherwise outlive the turn. The reply says what it stopped; messages that arrived meanwhile run as a turn of their own. |
| `/grant [session\|always]`, `/deny` | Answer a tool's ask for a [stored secret](secrets.md) or for root: the chat is shown who asks — the tool, or "bash (subagent)" for a child of the turn — the secret, and the command verbatim, indented under a blank line so its last line cannot be read as part of the instructions; a command too long for one message is cut with a tail saying so. Bare `/grant` is once; ten minutes without an answer is a no. Approval only: a password typed after the span is refused and pointed at `/password`. |
| `/password <pw>` | The [sudo password](secrets.md#sudo), for the ask that follows a yes where sudo turns out to want one. The ask shows the command again; ten minutes without an answer is a no, and so is `/deny`, which fails the sudo call. The password is in the chat's history the moment it is sent: the adapter deletes that message where the channel allows it, and the reply says whether to delete it yourself. It is held in memory until `/new` or the next gateway restart. `/password` alone answers with its usage line, and `/password` against the approval ask says which question is waiting. |
| `/unlock <master password>` | Open a [sealed secret store](secrets.md#a-master-password) for this gateway process. The password is in the chat's history the moment it is sent: the adapter deletes that message where the channel allows it, and the reply says whether to delete it yourself. `/unlock` alone answers with its usage line. A tool call that wants a sealed store says so in the room and is refused until one arrives — the password is never asked for as a reply, since a reply stays in the history. The gateway reads provider keys at start, while the store is still locked, so keep provider keys in `ilar.toml` on that box. |
| `/compact` | Replace this chat's conversation with one handover summary, as the context filling would; waits for a running turn. The summary goes to the daily note, the chat gets its size. |
| `/status` | This chat's model; whether a turn is running and for how long, or a compaction; subagents running and results held for delivery; an ask waiting for an answer; the context size after the last turn. |
| `/cost` (or `/usage`) | What this session has cost over its whole log: tokens in, how many of them cached, tokens out, and the price where the model is priced. |
| `/cron` | The jobs scheduled for this chat, and the gateway's own: schedule, next run, id. `/cron remove <id\|name>` takes one away; a name shared by several jobs is refused in favour of the id. Adding is done by asking — the model has the `cron` tool. |
| `/tasks` | Subagents working for this chat, with agent, description and how long, and results held for delivery. |
| `/whoami` | Your sender id and the chat id as the channel reports them — what `allow_from` wants — and the session key. A stranger never sees it: a stranger is never answered. |
| `/restart` | Answer, then stop the way a signal would and exit with code 75, which the shipped service unit restarts on. |
| `/help` | The list above. |

The name is matched case-blind, so a phone that capitalises the first
word still gets `/Help`. Only what a person types is read as a
command: text arriving through `ilar-gateway notify` reaches the model
as it is, so a script reporting "/new" does not reset a chat. On a
channel with buttons (Telegram), the asks that take a command as an
answer carry the answers as buttons; a tap is the command, from the
person who tapped.

## The home

The assistant's own things live in one directory, `gateway.home`,
`<state dir>/gateway/` unless set otherwise:

| | |
|---|---|
| `SOUL.md` | Who it is and how it talks. |
| `skills/`, `agents/`, `commands/` | Its own; the terminal agent's under `~/.config/ilar` are not read, nor the built-in skills, nor a working directory's `.ilar/skills`. A symlink shares one. |
| `memory/` | The core files, the notes, the daily notes. |
| `workspace/` | Where its sessions work. |
| `routes.json`, `cron.json`, `inbox/` | Chats, jobs, notifications. |
| `model` | The default for new chats, when `/model … --save` set one. |
| `deltachat/` | The channel's account, and `invite.txt`. |
| `telegram/` | Attachments fetched from Telegram. |
| `pending/` | Memory the review staged for `/approve`. |

The chats' sessions and the outbox of undelivered subagent results are
not there: they live in the core state directory beside a terminal
session's (`<state dir>/sessions/`, `<state dir>/outbox/`), so a backup
of the home alone does not hold the conversations.

Providers, keys and the `[gateway]` table itself stay in `ilar.toml`:
those are configuration; the home is the agent's own state, which it
will come to write itself.

## Where it is

After the base instructions every gateway session gets a short block
about its situation: that it is reached over a chat and answers
through the message tool, where its home and workspace are, that a
script can wake it with `ilar-gateway notify` and that it should use
that from cron jobs, services and long builds to report back, that
scheduled turns speak only through the message tool, and when the
session opened — an RFC 3339 stamp with the machine's own offset, so
a model that cannot run `date` still knows the date and the person's
time zone when it writes a schedule in UTC. That one ages with the
session, so every message that arrives afterwards carries its own
`<now>…</now>` stamp at the end of the conversation, where it costs
no cached prefix: "tomorrow at nine" is reckoned from the latest
stamp, not from the session's first moment. `ilar-gateway
prompt` prints the whole request a chat would get — model, request
options, the system prompt with this block and the core memory, and
every tool with its description and schema, the chat's own included —
like `ilar --print-prompt` does for a terminal session.

## Who it is: SOUL.md

A chat assistant needs a personality more than a coding agent does. A
gateway session reads `<home>/SOUL.md` where a terminal session reads
`~/.config/ilar/AGENTS.md`, and the workspace's own `SOUL.md` after
it, with `AGENTS.md` and `CLAUDE.md` as fallbacks in each of those two
places only. An assistant with no `SOUL.md` gets the base
instructions about tools and nothing else, so write one. Subagents
the assistant spawns are workers and read `AGENTS.md` from the home.

## Who may talk, and what the model may run

A channel names the senders it answers; anyone else is ignored
without a reply, since replying to a stranger is both a spam vector
and, on Delta Chat, an accepted contact request. A channel with no
allowlist refuses to start unless it is told `allow_anyone`.

The tool policy is enforced by construction, not by the prompt: a
denied tool is absent from the model's list, and the agents a chat
may spawn have their definitions narrowed before the spawner is
built, so a subagent cannot be the way around it. Safe mode is the
policy for a bot you do not want changing the machine.

## Memory that outlives a session

The same two tiers a terminal session has — see
[sessions](sessions.md#memory-that-outlives-a-session) for the core
files, their caps and the archive tools — kept under `<home>/memory/`
rather than per directory: the assistant is one and its home is where
it lives. `gateway.memory.enabled` is its own switch. The core is
injected into the system prompt once, when a chat's session opens, and
stays frozen for that session; it is never injected into a group chat.
A room's seat has no memory tools either — no `memory`, `memory_search`
or `memory_get` — and, since withholding the tools still left `read`
and `bash` pointed at the same files, no tool call from a room's seat
may name the memory directory at all: the call is refused before it
runs, and the refusal does not repeat the path.

That last part is a guard rail, not a boundary. It stops a model that
goes looking; it cannot stop a shell command that arrives at the files
by another spelling, and nothing inside one process can. An external
sandbox is still the security boundary — see the warning in the
[README](../README.md#safety).

What the assistant adds to the archive: the daily notes under `daily/`
receive every compaction handover, the review after a turn writes notes
and core entries on its own, and the weekly review promotes what
recurs. Because the review writes for it, the assistant is not shown
the standing "Remembering" section a terminal session opens with; the
review's prompt carries the same rule for a note's summary. An episode
in which the model used the `memory` tool itself is not reviewed at
all: it already decided what to keep, and a review would file the same
fact a second time. The
opening index reaches a private chat as it does a terminal session,
under `gateway.memory.index`; the per-prompt recall does too when
`gateway.memory.recall` is on, which it is not by default. A room gets
neither.

## Skills it writes itself

`skill_manage` lets the assistant keep its own procedures under
`<home>/skills/`, in the `SKILL.md` layout the `skill` tool reads:
create, patch (the passage to replace must occur once, so a patch
changes only what it names), rewrite, delete. Two rules travel in the
tool's description, both Hermes's: lessons, not logs — a distilled
rule with its reason, never the story of what happened — and patch a
skill that exists before creating one. A new skill loads at once and
is listed in the prompt from the next session on. A ledger,
`skills/.usage.json`, counts views and patches per skill for the
weekly review. The review after a turn may create or patch skills
through the same library.

## The review after a turn

Once a chat has been quiet for a while after a turn — by default just
before the provider's prompt cache would go cold, so the conversation
is served from cache — the assistant is asked, as an aside that records
nothing, whether anything in the episode was worth keeping: a
preference or correction, a fact about its world, a decision, a
workflow that worked. Only an episode with enough tool calls, or an
error, is asked, and "nothing" is a welcome answer. Otherwise the
answer is a plan of memory entries and notes, written through the
memory store, and the chat gets one line: "💾 remembered: …". With
`gateway.review.approval` the plan is staged instead, the chat is told
what it would remember, and `/pending`, `/approve` and `/reject`
decide. Unlike Hermes, there is no bias toward action: most episodes
should end in nothing.

## The weekly review

A cron job the gateway owns, `weekly`, kept in step with the
configuration at every start. It runs on a background session of its
own, addressed to whichever private chat was last heard from — its
report is about the person's memory, so a room is never the target,
and with no private chat on record the job is skipped — with a fixed
prompt: read the week's daily notes, promote what recurs into the core
memory through the `memory` tool so the caps hold, drop what is no
longer true, file the rest as notes, amend the notes the week
corrected and forget the ones it disproved, give a note that says
"yesterday" its date, merge overlapping skills through `skill_manage`,
and send one message saying what changed. Right before
it, a sweep that needs no model moves skills unused for ninety days to
`skills/.archive/` and names the ones unused for thirty, so the prompt
can ask about them.

## Scheduled turns: cron and heartbeat

The model has a `cron` tool: add a named prompt with a five-field cron
expression, an interval or a one-shot time, addressed to its own chat
or a known one; list; remove. Jobs live in `<home>/cron.json`.
A due job runs on its own session, `cron:<id>`, homed on the chat it
is for; a one-shot retires after firing. The heartbeat is the same
kind of turn on a fixed interval, on `heartbeat:<channel>:<chat>` for
each configured chat.

Neither kind of turn delivers its final text. A scheduled turn reaches
the chat only through the message tool, so a job or a heartbeat with
nothing to say says nothing.

What a scheduled turn — or another chat's turn — sends to a chat is
not in that chat's session, yet the person reads it there and answers
it. So the chat's next turn is handed those messages first, in a
`<sent-meanwhile>` block with the time and the sending session, and
"no, leave it" is read as the answer to the heartbeat's question, not
to whatever the chat talked about last. The block is kept in memory
until that turn; a restart in between drops it.

Nobody is watching a scheduled turn, so it is never the one to ask for
a [secret](secrets.md): an ungranted one is refused on the spot, with
the `ilar secret grant NAME --tool bash` line that allows it for good.
A job that needs a secret needs a standing grant.

A job whose turn fails is not silent about it: the chat gets one line,
"Job <name> failed: …", and a one-shot — which `take_due` has already
retired — is scheduled once more a minute later, then not again. A
heartbeat says nothing about its own failures; it is the kind of turn
nobody asked for. Since a model under `safe_mode` cannot run `date`,
the situation block carries the time the session opened as an RFC 3339
stamp with the machine's offset, and the tool takes cron expressions
in UTC.

## Replying: the message tool

Every gateway session has a `message` tool that knows its chat. It is
always present, whatever the tool policy says: a chat with no way to
answer is not a chat. The
model replies by calling it, so it can send several messages, attach
files, or say nothing; the turn's final text is delivered only when
the model sent nothing itself, and then exactly once; a turn that ends
with neither — a model that spent its output thinking — is reported to
the chat rather than answered with silence. Another chat can
be named with `channel` and `chat`, but only one that has written to
the bot: the model does not open conversations with strangers. The
tool's description carries the channel's delivery constraints (for
Delta Chat: plain text, files by path). Delta Chat folds a bubble past
38 display lines — a display line being 100 characters or a line
break, whichever comes first — behind "Show full message", so the
adapter sends a long text as several bubbles of at most 34 such lines,
split at line breaks; the model writes it whole. A text that fits one
bubble rides along as the first attachment's caption; a longer one
goes out as its own bubbles before the files, since a folded caption
would hide the answer behind the picture.
A send the channel refuses is tried again: four attempts, waiting
`gateway.send_retry_secs` between them, which outlasts a channel that
is reconnecting. If it still will not go, the chat is told what was lost
along with the text of it, and the seat's next turn is handed the same
news before its prompt: the tool answered "sent to …" when it queued
the message, and only that corrects it.
The tool refuses what cannot be meant: a chat that has
never written (it names the ones that have), a file that is not there,
and a text that speaks of an attachment while `media` is empty — the
last unless the call says `no_attachment: true`, for a text that means
it. A session key given as `channel` is taken apart, not doubled.
