//! The transcript model and how one entry becomes rendered rows.
//!
//! `Line_` is the model: user turns, assistant text, thoughts, tool calls
//! and their nested subagent activity. Everything here turns that model
//! into styled rows for a given width, and applies loop events to it.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use ilar::agent::{LoopEvent, TurnOutcome};

use crate::text::{
    Truncation, bounded_detail, format_bytes, format_elapsed, safe_lines, safe_text,
    truncate_display, wrap_markdown_line, wrap_styled_line,
};
use crate::theme::{ERROR, MUTED, RUNNING as TOOL_ACTIVE};
use crate::{diff, markdown, theme};

/// A rendered line in the transcript.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Tool entries own bounded detail and nested agent activity.
pub(crate) enum Line_ {
    /// What the person said; `at` is when, shown at the row's right.
    User {
        text: String,
        at: Option<Stamp>,
    },
    Task {
        id: String,
        text: String,
        expanded: bool,
    },
    Job {
        id: String,
        text: String,
        expanded: bool,
    },
    /// The handover a compaction left behind, folded. It opens every
    /// restored session that has ever been compacted, and as a wall of
    /// muted `—` rows it pushed the conversation off the screen before
    /// the conversation started. One row, with the summary behind it.
    Note {
        id: String,
        text: String,
        expanded: bool,
    },
    /// A reply; `at` is when it started arriving, or when a restored
    /// one was recorded.
    Assistant {
        text: String,
        at: Option<Stamp>,
    },
    Thought {
        /// Click-target id; empty for nested subagent previews, which are
        /// not expandable.
        id: String,
        text: String,
        complete: bool,
        expanded: bool,
    },
    Tool {
        id: String,
        group_id: String,
        name: String,
        kind: ToolKind,
        arguments: String,
        argument_detail: String,
        diff: Vec<diff::DiffLine>,
        /// Live output tail while the tool runs (bash builds etc.).
        tail: String,
        result: Option<String>,
        state: ToolState,
        progress: ToolProgress,
        expanded: bool,
        full: bool,
        child_lines: Vec<Line_>,
        child_group: u64,
        child_running: bool,
        child_session_id: Option<String>,
    },
    /// A message the *parent* sent into a subagent's session — a
    /// `task_message` call, replayed. It is a user message on the
    /// wire, and labelling it `you` inside a child's timeline claimed
    /// the person had typed something they never saw.
    Incoming(String),
    System(String),
}

/// When a message was sent, in the reader's own time zone.
pub(crate) type Stamp = chrono::DateTime<chrono::Local>;

impl Line_ {
    /// A user message with no time to show.
    pub(crate) fn user(text: String) -> Self {
        Self::User { text, at: None }
    }

    /// A reply with no time to show.
    pub(crate) fn assistant(text: String) -> Self {
        Self::Assistant { text, at: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolState {
    Running,
    Complete,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ToolKind {
    #[default]
    Tool,
    Agent {
        name: String,
        /// Explicit per-task model override, shown next to the agent name.
        model: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolProgress {
    None,
    Receiving {
        received_bytes: u64,
        last_data: std::time::Instant,
    },
    Queued,
    Executing {
        received_bytes: u64,
        started: std::time::Instant,
    },
}

/// Blank rows held below the transcript so the newest line has room to
/// breathe instead of sitting on the input box's border. Counted as
/// content, so following the tail actually shows them.
const TAIL_PADDING_ROWS: usize = 1;

/// Rendered rows, kept across frames so a streaming delta re-renders
/// only what it touched.
///
/// Change detection is by *mark*, not by comparison: the model is far
/// too large to clone and diff per token, so whoever mutates it says
/// which line index it started at (`mark_dirty_from`). Marks are only
/// trusted while they account for every revision bump since the last
/// update — an unmarked bump breaks the chain and the next update
/// rebuilds everything. A missed mark therefore costs work, never
/// correctness.
#[derive(Default)]
pub(crate) struct TranscriptRenderCache {
    width: Option<u16>,
    /// Revision of the last mark or update; marks must chain from it.
    revision: Option<u64>,
    /// Lowest line index whose rows may be stale as of `revision`.
    /// `usize::MAX` means nothing has changed since the last update.
    dirty_from: usize,
    /// The query `entries[..].matches` were scanned for.
    query: Option<String>,
    entries: Vec<CachedTranscriptEntry>,
    /// The rows the last frame asked for, as `(start, count)`: what the
    /// animation pass considers on screen. An animated entry outside it
    /// keeps last frame's rows — its spinner is a frame behind when it
    /// scrolls into view, and it is re-rendered on that frame.
    viewport: std::cell::Cell<Option<(usize, usize)>>,
    #[cfg(test)]
    pub(crate) rebuilds: usize,
    /// Rows `matching_rows` has lowercased and scanned, ever.
    #[cfg(test)]
    pub(crate) searched_rows: usize,
}

struct CachedTranscriptEntry {
    /// The `lines` range this entry renders, so a mark can name the
    /// entries it invalidates.
    range: std::ops::Range<usize>,
    /// Group identity for a run of tool calls; `None` for a lone line.
    group: Option<CachedGroup>,
    /// Spinners and elapsed times move without the model changing.
    animated: bool,
    rows: EntryRows,
    /// Row offsets within `rows` matching the cache's query; `None`
    /// until scanned, which is what keeps search off untouched rows.
    matches: Option<Vec<usize>>,
    /// Child timelines rendered for this entry's agent rows, so the
    /// animation pass can put them back rather than build them again.
    children: EntryMemo,
}

struct CachedGroup {
    id: String,
    expanded: bool,
    child: bool,
}

impl CachedTranscriptEntry {
    /// Borrow the entry back out of the model — enough to re-render an
    /// animated row without rescanning the transcript for its bounds.
    fn borrow<'a>(&self, lines: &'a [Line_]) -> TranscriptEntry<'a> {
        match &self.group {
            None => TranscriptEntry::Item(&lines[self.range.start]),
            Some(group) => TranscriptEntry::ToolGroup {
                id: group.id.clone(),
                calls: &lines[self.range.clone()],
                expanded: group.expanded,
                child: group.child,
            },
        }
    }
}

/// One unit of the transcript as rendered: a line, or a run of adjacent
/// tool calls shown as one collapsible group. Borrowed from the model —
/// building these must stay cheap enough to do per streaming delta.
#[derive(Debug)]
pub(crate) enum TranscriptEntry<'a> {
    Item(&'a Line_),
    ToolGroup {
        id: String,
        calls: &'a [Line_],
        expanded: bool,
        child: bool,
    },
}

impl TranscriptEntry<'_> {
    pub(crate) fn is_child(&self) -> bool {
        matches!(self, Self::ToolGroup { child: true, .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptHitTarget {
    ToolGroup(String),
    Tool(String),
    Thought(String),
}

#[derive(Clone)]
pub(crate) struct TranscriptRow {
    pub(crate) line: Line<'static>,
    pub(crate) target: Option<TranscriptHitTarget>,
}

/// One entry's rendered rows, as runs. A run is either the entry's own
/// rows or a child timeline shared with the [`EntryMemo`] that
/// rendered it: the animation pass rebuilds an agent row's header every
/// frame, and the timeline under it — the largest thing in the
/// transcript — is put back by reference rather than copied row by row.
#[derive(Default)]
pub(crate) struct EntryRows {
    runs: Vec<RowRun>,
    len: usize,
}

enum RowRun {
    Own(Vec<TranscriptRow>),
    Shared(std::sync::Arc<[TranscriptRow]>),
}

impl RowRun {
    fn as_slice(&self) -> &[TranscriptRow] {
        match self {
            RowRun::Own(rows) => rows,
            RowRun::Shared(rows) => rows,
        }
    }
}

impl EntryRows {
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn runs(&self) -> impl Iterator<Item = &[TranscriptRow]> {
        self.runs.iter().map(RowRun::as_slice)
    }

    fn iter(&self) -> impl Iterator<Item = &TranscriptRow> {
        self.runs().flatten()
    }

    fn get(&self, index: usize) -> Option<&TranscriptRow> {
        let mut skip = index;
        for run in self.runs() {
            if skip < run.len() {
                return Some(&run[skip]);
            }
            skip -= run.len();
        }
        None
    }

    fn push(&mut self, row: TranscriptRow) {
        self.len += 1;
        if let Some(RowRun::Own(rows)) = self.runs.last_mut() {
            rows.push(row);
        } else {
            self.runs.push(RowRun::Own(vec![row]));
        }
    }

    fn insert_front(&mut self, row: TranscriptRow) {
        self.len += 1;
        self.runs.insert(0, RowRun::Own(vec![row]));
    }

    /// Put a rendered child timeline in place, by reference.
    fn share(&mut self, rows: std::sync::Arc<[TranscriptRow]>) {
        self.len += rows.len();
        self.runs.push(RowRun::Shared(rows));
    }

    fn append(&mut self, mut other: EntryRows) {
        self.len += other.len;
        self.runs.append(&mut other.runs);
    }

    /// One flat vector, for a nested timeline or a test. A shared run
    /// is copied here — which is what the runs exist to avoid on the
    /// frame path, and is fine off it.
    fn into_vec(self) -> Vec<TranscriptRow> {
        let mut rows = Vec::with_capacity(self.len);
        for run in self.runs {
            match run {
                RowRun::Own(own) => rows.extend(own),
                RowRun::Shared(shared) => rows.extend(shared.iter().cloned()),
            }
        }
        rows
    }

    /// Child timelines held by reference, for the test that pins the
    /// animation pass to sharing rather than copying.
    #[cfg(test)]
    fn shared_runs(&self) -> Vec<&std::sync::Arc<[TranscriptRow]>> {
        self.runs
            .iter()
            .filter_map(|run| match run {
                RowRun::Shared(rows) => Some(rows),
                RowRun::Own(_) => None,
            })
            .collect()
    }
}

impl From<Vec<TranscriptRow>> for EntryRows {
    fn from(rows: Vec<TranscriptRow>) -> Self {
        EntryRows {
            len: rows.len(),
            runs: vec![RowRun::Own(rows)],
        }
    }
}

impl Extend<TranscriptRow> for EntryRows {
    fn extend<I: IntoIterator<Item = TranscriptRow>>(&mut self, rows: I) {
        for row in rows {
            self.push(row);
        }
    }
}

/// What one cached entry keeps between renders of itself.
///
/// Child timelines, so an agent row that only *animates* does not
/// re-render the subagent transcript hanging off it. An entry
/// re-rendered by the animation pass is, by the cache's own invariant,
/// unchanged in the model — every change is marked, and a mark rebuilds
/// the entry outright — so the only thing that moved is the clock.
/// Rebuilding a live child's whole transcript at 20 fps is precisely
/// what made watching a subagent expensive.
///
/// And the settled blocks of a streaming reply, so a delta renders the
/// open paragraph rather than the message so far.
#[derive(Default)]
struct EntryMemo {
    rows: std::collections::HashMap<String, std::sync::Arc<[TranscriptRow]>>,
    /// Set on the animation pass: reuse what is stored instead of
    /// rendering it again.
    reuse: bool,
    /// The settled part of a streaming reply, rendered once.
    reply: Option<ReplyMemo>,
    /// Child timelines actually rendered, ever.
    #[cfg(test)]
    renders: usize,
}

/// A streaming reply's rows up to its last settled block, so each delta
/// renders the open paragraph rather than the whole message again —
/// which was quadratic over one long reply.
///
/// "Settled" is a blank line outside a code fence: the renderer is
/// line-by-line with only fence state carried across lines, and a
/// separator is flushed before the block that follows it, so a split
/// there renders the same in two halves as in one. Pinned by
/// `a_reply_rendered_in_deltas_matches_one_rendered_whole`.
///
/// The rows are for one width. The cache drops every entry when the
/// width changes, and this goes with them; nothing else may reuse it.
struct ReplyMemo {
    /// The text the blocks are for; the next text must extend it.
    prefix: String,
    /// One run per settle, so a new block settling costs that block
    /// and not a copy of every row before it.
    blocks: Vec<std::sync::Arc<[TranscriptRow]>>,
}

impl ReplyMemo {
    fn drew_rows(&self) -> bool {
        self.blocks.iter().any(|block| !block.is_empty())
    }
}

/// The byte length of `text` up to the start of its last blank line
/// outside a code fence — the longest prefix whose rendering the
/// remainder cannot change. Scanned from `from`, which must be the
/// start of a line outside a fence (zero, or a value this returned for
/// a prefix of `text`), so a delta pays for its tail and not for the
/// reply so far. `from` when there is no later such line.
fn settled_prefix_len(text: &str, from: usize) -> usize {
    let mut code_fence: Option<(char, usize)> = None;
    let mut at = from;
    let mut settled = from;
    for raw in text[from..].split_inclusive('\n') {
        // An unterminated last line is still arriving: a lone space
        // reads as blank now and as the indent of a paragraph a delta
        // later, and a split taken on it would leave the separator on
        // the wrong side. Only a finished line can settle anything.
        if !raw.ends_with('\n') {
            break;
        }
        // The renderer's own reading of the line — sanitized, then its
        // fence rule — so the two agree on what is inside a block.
        let line = markdown::sanitize(raw);
        let line = line.trim_end_matches('\n');
        if let Some((fence, length, suffix)) = markdown::fence(line.trim_start()) {
            match code_fence {
                Some((open, open_length))
                    if fence == open && length >= open_length && suffix.trim().is_empty() =>
                {
                    code_fence = None;
                }
                Some(_) => {}
                None => code_fence = Some((fence, length)),
            }
        } else if code_fence.is_none() && line.trim().is_empty() && at > 0 {
            settled = at;
        }
        at += raw.len();
    }
    settled
}

/// Room for a message's time at the right of its first row. The body
/// gives up those columns on every row, so it wraps once and evenly; a
/// terminal too narrow for both keeps the body and drops the time.
fn stamp_layout(at: Option<Stamp>, width: u16) -> (u16, Option<String>) {
    const MIN_BODY: u16 = 32;
    let Some(at) = at else {
        return (width, None);
    };
    let stamp = stamp_text(at, chrono::Local::now());
    let reserve = stamp.chars().count() as u16 + 1;
    if width < reserve + MIN_BODY {
        return (width, None);
    }
    (width - reserve, Some(stamp))
}

/// To the second, so the gap between two messages reads off the screen;
/// a message from another day says which.
fn stamp_text(at: Stamp, now: Stamp) -> String {
    let format = if at.date_naive() == now.date_naive() {
        "%H:%M:%S"
    } else {
        "%b %-d %H:%M:%S"
    };
    at.format(format).to_string()
}

/// Pad `row` to the body's width and put the time after it, muted.
fn put_stamp(row: &mut Line<'static>, body: usize, stamp: &str) {
    let pad = body.saturating_sub(row.width()) + 1;
    row.spans.push(Span::raw(" ".repeat(pad)));
    row.spans
        .push(Span::styled(stamp.to_string(), Style::default().fg(MUTED)));
}

/// A message's rows wrapped at the `body` width of its [`stamp_layout`],
/// with `stamp` on the first row when there is one.
fn stamped_rows(lines: Vec<Line<'static>>, body: u16, stamp: Option<&str>) -> Vec<Line<'static>> {
    let mut rows: Vec<_> = lines
        .into_iter()
        .flat_map(|line| wrap_entry_line(line, body as usize))
        .collect();
    if let (Some(stamp), Some(first)) = (stamp, rows.first_mut()) {
        put_stamp(first, body as usize, stamp);
    }
    rows
}

/// An assistant reply's rows, through the memo: the settled prefix is
/// put back by reference, and only what streamed since it is rendered.
fn reply_rows(
    text: &str,
    at: Option<Stamp>,
    width: u16,
    memo: &mut Option<ReplyMemo>,
) -> EntryRows {
    let kept = memo
        .take()
        .filter(|memo| !memo.prefix.is_empty() && text.starts_with(&memo.prefix));
    let done = kept.as_ref().map_or(0, |memo| memo.prefix.len());
    // Monotone: a blank line outside a fence stays one however the text
    // grows, since fence state at a point depends only on what precedes
    // it — which is what lets the scan start where the last one ended.
    let split = settled_prefix_len(text, done);
    // `continued` is whether rows were *drawn* above, not whether text
    // was consumed: leading blank lines settle and render nothing, and
    // a separator flushed over nothing would be a row the whole render
    // does not have.
    // Every part wraps at the body width; only the part that draws the
    // first row carries the time.
    let (body, stamp) = stamp_layout(at, width);
    let part = |from: usize, to: usize, continued: bool| {
        stamped_rows(
            assistant_lines(&text[from..to], body, continued),
            body,
            stamp.as_deref().filter(|_| !continued),
        )
        .into_iter()
        .map(|line| TranscriptRow { line, target: None })
    };
    let mut settled = kept.unwrap_or(ReplyMemo {
        prefix: String::new(),
        blocks: Vec::new(),
    });
    if split > done {
        let continued = settled.drew_rows();
        settled
            .blocks
            .push(part(done, split, continued).collect::<Vec<_>>().into());
        settled.prefix = text[..split].to_string();
    }
    let mut rows = EntryRows::default();
    for block in &settled.blocks {
        rows.share(std::sync::Arc::clone(block));
    }
    rows.extend(part(split, text.len(), settled.drew_rows()));
    if split > 0 {
        *memo = Some(settled);
    }
    rows
}

impl EntryMemo {
    /// The child rows for tool `id`, rendered or remembered. `keep` says
    /// whether this row can come back through the animation pass at all;
    /// a row that cannot must drop what it stored, or a group animated
    /// by one live sibling would redraw its finished siblings from a
    /// stale copy.
    ///
    /// Shared, not cloned: the memo and the entry hold the same rows,
    /// and a reuse is a reference count rather than a copy of every
    /// span of a subagent's transcript, twenty times a second.
    fn child_rows(
        &mut self,
        id: &str,
        keep: bool,
        render: impl FnOnce() -> Vec<TranscriptRow>,
    ) -> std::sync::Arc<[TranscriptRow]> {
        if self.reuse
            && let Some(rows) = self.rows.get(id)
        {
            return std::sync::Arc::clone(rows);
        }
        let rows: std::sync::Arc<[TranscriptRow]> = render().into();
        #[cfg(test)]
        {
            self.renders += 1;
        }
        if keep {
            self.rows
                .insert(id.to_string(), std::sync::Arc::clone(&rows));
        } else {
            self.rows.remove(id);
        }
        rows
    }
}

impl TranscriptRenderCache {
    /// Drop everything: rows rendered at one width say nothing about
    /// another. Line edits do not need this — they mark instead.
    fn invalidate(&mut self) {
        self.revision = None;
        self.dirty_from = 0;
        self.entries.clear();
        self.query = None;
    }

    /// Record that `from` is the lowest line index whose rows may have
    /// changed at `revision` (the value the revision counter now holds).
    /// Marks narrow the next rebuild; they never widen what is
    /// considered clean, and a bump that arrives unmarked resets to a
    /// full rebuild.
    pub(crate) fn mark_dirty_from(&mut self, from: usize, revision: u64) {
        self.dirty_from = if self.revision == Some(revision.wrapping_sub(1)) {
            self.dirty_from.min(from)
        } else {
            0
        };
        self.revision = Some(revision);
    }

    pub(crate) fn update(
        &mut self,
        lines: &[Line_],
        expanded_groups: &std::collections::HashSet<String>,
        revision: u64,
        width: u16,
        now: std::time::Instant,
        activity_started: std::time::Instant,
    ) {
        if self.width != Some(width) {
            self.width = Some(width);
            self.invalidate();
        }
        let dirty_from = if self.revision == Some(revision) {
            self.dirty_from
        } else {
            0
        };
        // Grouping restarts at the entry that owns the first dirty line,
        // so a run of tool calls that grew regroups as a whole.
        let mut resume = self
            .entries
            .iter()
            .position(|entry| entry.range.end > dirty_from)
            .unwrap_or(self.entries.len());
        // A run of adjacent tool calls is one entry, so a call arriving
        // at a group's edge joins the run rather than starting a second
        // group beside it. A plain tool sitting where a group ends is
        // proof the grouping is stale — the group swallows anything it
        // can, so it could not have been there last time. One step back
        // is enough: two tool groups are never adjacent.
        if resume > 0
            && self.entries[resume - 1].group.is_some()
            && matches!(
                lines.get(self.entries[resume - 1].range.end),
                Some(Line_::Tool {
                    kind: ToolKind::Tool,
                    ..
                })
            )
        {
            resume -= 1;
        }
        let mut line = self
            .entries
            .get(resume)
            .map(|entry| entry.range.start)
            .unwrap_or_else(|| self.entries.last().map_or(0, |entry| entry.range.end))
            .min(lines.len());
        // The first entry rebuilt is usually the one that streamed: its
        // settled rows carry over, so a delta renders the open paragraph
        // and not the reply so far. Only to a reply at the same line —
        // a memo parked on any other entry would sit there unread.
        let mut carried = self
            .entries
            .get_mut(resume)
            .filter(|entry| {
                entry.range.start == line
                    && matches!(lines.get(line), Some(Line_::Assistant { .. }))
            })
            .and_then(|entry| entry.children.reply.take());
        self.entries.truncate(resume);
        while line < lines.len() {
            let (entry, next) = transcript_entry_at(lines, expanded_groups, line);
            let index = self.entries.len();
            let mut children = EntryMemo {
                reply: carried.take(),
                ..EntryMemo::default()
            };
            let rows = spaced_entry_rows(
                &entry,
                index,
                expanded_groups,
                width,
                now,
                activity_started,
                &mut children,
            );
            // Only the last line streams. A reply with anything after it
            // is finished, and its memo would be a second copy of its
            // text kept for nothing — for every reply of a restored
            // session.
            if next < lines.len() {
                children.reply = None;
            }
            self.entries.push(CachedTranscriptEntry {
                range: line..next,
                group: match &entry {
                    TranscriptEntry::Item(_) => None,
                    TranscriptEntry::ToolGroup {
                        id,
                        expanded,
                        child,
                        ..
                    } => Some(CachedGroup {
                        id: id.clone(),
                        expanded: *expanded,
                        child: *child,
                    }),
                },
                animated: transcript_entry_animated(&entry),
                rows,
                matches: None,
                children,
            });
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
            line = next;
        }
        // Rows kept from before the first dirty line still animate —
        // the ones on screen. A spinner nobody can see is not worth a
        // render at 20 fps, and an expanded agent row is the largest
        // entry there is.
        let viewport = self.viewport.get();
        let mut base = 0;
        for index in 0..resume {
            let top = base;
            base += self.entries[index].rows.len();
            if !self.entries[index].animated {
                continue;
            }
            if let Some((start, count)) = viewport
                && (base <= start || top >= start.saturating_add(count))
            {
                continue;
            }
            let entry = self.entries[index].borrow(lines);
            // Only the clock moved: the child timelines under this entry
            // are the ones already rendered.
            let mut children = std::mem::take(&mut self.entries[index].children);
            children.reuse = true;
            let rows = spaced_entry_rows(
                &entry,
                index,
                expanded_groups,
                width,
                now,
                activity_started,
                &mut children,
            );
            children.reuse = false;
            let cached = &mut self.entries[index];
            cached.rows = rows;
            cached.matches = None;
            cached.children = children;
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        self.revision = Some(revision);
        self.dirty_from = usize::MAX;
    }

    /// Child timelines rendered since the entries holding them were
    /// last rebuilt — the count an animating agent row must not grow.
    #[cfg(test)]
    pub(crate) fn child_renders(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.children.renders)
            .sum()
    }

    pub(crate) fn row_count(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.rows.len())
            .sum::<usize>()
            + TAIL_PADDING_ROWS
    }

    /// Whether the transcript has said anything yet. `row_count` cannot
    /// answer this: it always counts [`TAIL_PADDING_ROWS`], so it is
    /// never zero and an emptiness test against it is always false.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.iter().all(|entry| entry.rows.is_empty())
    }

    /// Absolute indices of rows whose text contains `query`
    /// (case-insensitive), in row order. Per-entry results are kept, so
    /// a streaming delta only rescans the entry it re-rendered — and a
    /// query that *extends* the previous one (each keystroke while
    /// typing) filters the previous match sets instead of rescanning
    /// the transcript.
    pub(crate) fn matching_rows(&mut self, query: &str) -> Vec<usize> {
        if query.trim().is_empty() {
            self.query = None;
            return Vec::new();
        }
        let needle = query.to_lowercase();
        if self.query.as_deref() != Some(query) {
            // Prefix-of-the-*needle*, not of the raw query: Unicode
            // lowercasing is not concatenative (a Greek final sigma
            // un-finalizes when a letter follows), and the subset
            // argument — rows matching the long needle all matched the
            // short one — only holds when the old needle literally
            // prefixes the new.
            let extends = self
                .query
                .as_deref()
                .is_some_and(|old| !old.is_empty() && needle.starts_with(&old.to_lowercase()));
            self.query = Some(query.to_string());
            for entry in &mut self.entries {
                match (&mut entry.matches, extends) {
                    (Some(kept), true) => {
                        kept.retain(|&offset| {
                            entry
                                .rows
                                .get(offset)
                                .is_some_and(|row| row_contains(row, &needle))
                        });
                    }
                    (slot, _) => *slot = None,
                }
            }
        }
        let mut matches = Vec::new();
        let mut base = 0usize;
        for entry in &mut self.entries {
            if entry.matches.is_none() {
                #[cfg(test)]
                {
                    self.searched_rows += entry.rows.len();
                }
                entry.matches = Some(matching_row_offsets(entry.rows.iter(), &needle));
            }
            matches.extend(entry.matches.iter().flatten().map(|offset| base + *offset));
            base += entry.rows.len();
        }
        matches
    }

    pub(crate) fn visible_rows(
        &self,
        start: usize,
        count: usize,
        trailing: &[Line<'static>],
    ) -> Vec<TranscriptRow> {
        self.viewport.set(Some((start, count)));
        let mut skip = start;
        let mut remaining = count;
        let mut output = Vec::with_capacity(count.min(128));
        let trailing = trailing
            .iter()
            .cloned()
            .map(|line| TranscriptRow { line, target: None })
            .collect::<Vec<_>>();
        let padding = vec![
            TranscriptRow {
                line: Line::default(),
                target: None,
            };
            TAIL_PADDING_ROWS
        ];
        for rows in self
            .entries
            .iter()
            .flat_map(|entry| entry.rows.runs())
            .chain(std::iter::once(trailing.as_slice()))
            .chain(std::iter::once(padding.as_slice()))
        {
            if remaining == 0 {
                break;
            }
            if skip >= rows.len() {
                skip -= rows.len();
                continue;
            }
            let available = rows.len() - skip;
            let take = available.min(remaining);
            output.extend(rows[skip..skip + take].iter().cloned());
            remaining -= take;
            skip = 0;
        }
        output
    }
}

pub(crate) fn reasoning_summary_title(summary: &str) -> String {
    let first = summary.trim_start().lines().next().unwrap_or("").trim();
    let title = first
        .strip_prefix("**")
        .and_then(|heading| heading.split_once("**").map(|(title, _)| title))
        .or_else(|| {
            first.starts_with('#').then(|| {
                first
                    .trim_start_matches('#')
                    .trim()
                    .trim_end_matches('#')
                    .trim()
            })
        })
        .unwrap_or_else(|| first.trim_matches('*'))
        .trim();
    if title.is_empty() {
        "reasoning".into()
    } else {
        safe_text(title)
    }
}

/// Whether one row's text contains an already-lowercased `needle`.
fn row_contains(row: &TranscriptRow, needle: &str) -> bool {
    let text: String = row
        .line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    text.to_lowercase().contains(needle)
}

/// Row offsets whose text contains an already-lowercased `needle`.
fn matching_row_offsets<'a>(
    rows: impl Iterator<Item = &'a TranscriptRow>,
    needle: &str,
) -> Vec<usize> {
    rows.enumerate()
        .filter(|(_, row)| row_contains(row, needle))
        .map(|(offset, _)| offset)
        .collect()
}

/// An entry's rows plus the blank row that spaces it from the entry
/// above.
#[allow(clippy::too_many_arguments)]
fn spaced_entry_rows(
    entry: &TranscriptEntry,
    index: usize,
    expanded_groups: &std::collections::HashSet<String>,
    width: u16,
    now: std::time::Instant,
    activity_started: std::time::Instant,
    children: &mut EntryMemo,
) -> EntryRows {
    let mut rows = entry_rows(
        entry,
        expanded_groups,
        width,
        now,
        activity_started,
        false,
        children,
    );
    if index > 0 && !entry.is_child() {
        rows.insert_front(TranscriptRow {
            line: Line::default(),
            target: None,
        });
    }
    rows
}

/// The entry beginning at `start`, and the index after it. Adjacent
/// plain tool calls collapse into one group; everything else is one
/// line, one entry.
fn transcript_entry_at<'a>(
    lines: &'a [Line_],
    expanded_groups: &std::collections::HashSet<String>,
    start: usize,
) -> (TranscriptEntry<'a>, usize) {
    let Line_::Tool {
        id: first_call_id,
        group_id,
        kind: ToolKind::Tool,
        ..
    } = &lines[start]
    else {
        return (TranscriptEntry::Item(&lines[start]), start + 1);
    };
    let mut end = start;
    while end < lines.len()
        && matches!(
            &lines[end],
            Line_::Tool {
                kind: ToolKind::Tool,
                ..
            }
        )
    {
        end += 1;
    }
    let id = format!("{group_id}:{first_call_id}");
    (
        TranscriptEntry::ToolGroup {
            expanded: expanded_groups.contains(&id),
            id,
            calls: &lines[start..end],
            child: start > 0 && matches!(lines[start - 1], Line_::Thought { .. }),
        },
        end,
    )
}

pub(crate) fn transcript_entries<'a>(
    lines: &'a [Line_],
    expanded_groups: &std::collections::HashSet<String>,
) -> Vec<TranscriptEntry<'a>> {
    let mut entries = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let (entry, next) = transcript_entry_at(lines, expanded_groups, index);
        entries.push(entry);
        index = next;
    }
    entries
}

/// A user message's display text: the words, then one marker line per
/// attached image (the payload itself never renders).
pub(crate) fn user_text_with_images(text: &str, images: &[ilar::session::ImageContent]) -> String {
    format!("{text}{}", ilar::image::attachment_markers(images))
}

/// One line for a message that has not been sent yet — the pending
/// strip and the pending manager both have a single row to say what is
/// waiting, where the transcript has as many lines as it likes. The
/// attachments are counted rather than listed, but they are named: a
/// queued message whose image had silently vanished would look exactly
/// like one that still has it.
pub(crate) fn pending_summary(message: &ilar::agent::Steer) -> String {
    let text = message.text.replace('\n', " ");
    match message.images.len() {
        0 => text,
        1 => format!("{text} · 1 image"),
        count => format!("{text} · {count} images"),
    }
}

/// A message row: the speaker's label on the first line, blank space
/// of the same width under it, and the words beside both.
fn speaker_lines(
    text: &str,
    label: &'static str,
    colour: ratatui::style::Color,
) -> Vec<Line<'static>> {
    let blank = " ".repeat(label.len());
    safe_lines(text)
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            Line::from(vec![
                Span::styled(
                    if index == 0 { label } else { blank.as_str() }.to_string(),
                    theme::title(colour),
                ),
                Span::styled(text, Style::default().fg(theme::PRIMARY)),
            ])
        })
        .collect()
}

/// The hover affordance: underline what a click on this row would
/// act on. Whitespace and box-drawing spans (indent, branch glyphs)
/// are structure, not content, and stay bare.
///
/// A disclosure glyph is not structure here: on a tool row it *is*
/// the thing the click acts on, so it underlines with the words. The
/// sidebar's row markers are a different case and have their own
/// predicate — widening this one punched a hole in the middle of
/// every tool row's underline.
pub(crate) fn underline_content_spans(line: &mut Line<'static>) {
    for span in &mut line.spans {
        let structural = span
            .content
            .chars()
            .all(|c| c.is_whitespace() || ('\u{2500}'..='\u{257F}').contains(&c));
        if !structural {
            span.style = span
                .style
                .add_modifier(ratatui::style::Modifier::UNDERLINED);
        }
    }
}

/// One row, ghosted: every colour mapped to the muted tone, every
/// modifier dropped, backgrounds included. A session offered but not
/// yet resumed is shown this way — visibly not the conversation, and
/// unmistakable against any theme, since the muted tone is the one
/// every one of them damps.
pub(crate) fn ghosted(mut line: Line<'static>) -> Line<'static> {
    for span in &mut line.spans {
        span.style = Style::default().fg(MUTED);
    }
    line.style = Style::default().fg(MUTED);
    line
}

/// Wrap one entry line keeping its gutter: the label a row leads with
/// (`you  `, `—    `, `task `, `▸ Thought: `, or plain indent) is
/// repeated as blank space on every continuation row, so a wrapped
/// prompt or note stays under its label instead of falling back to
/// column 0. A leading span counts as the gutter when it is all
/// whitespace or ends in a space — every label does, and no content
/// span starts a row that way.
pub(crate) fn wrap_entry_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let gutter = line
        .spans
        .first()
        .map(|span| span.content.as_ref())
        .filter(|text| !text.is_empty() && (text.ends_with(' ') || text.trim().is_empty()))
        .map(UnicodeWidthStr::width)
        .filter(|gutter| *gutter < width / 2)
        .unwrap_or(0);
    if gutter == 0 || line.width() <= width {
        return wrap_styled_line(line, width);
    }
    let mut spans = line.spans.into_iter();
    let label = spans.next().expect("a gutter is a first span");
    let body = Line::from(spans.collect::<Vec<_>>());
    wrap_styled_line(body, width - gutter)
        .into_iter()
        .enumerate()
        .map(|(index, mut row)| {
            let lead = if index == 0 {
                label.clone()
            } else {
                Span::styled(" ".repeat(gutter), label.style)
            };
            row.spans.insert(0, lead);
            row
        })
        .collect()
}

/// Toggle a tool row's expansion. The index returned is the *top-level*
/// one — a row nested inside an agent's child timeline reports the row
/// that contains it — because that is what the render cache marks, and
/// nothing above the toggled row can move.
pub(crate) fn toggle_tool_expansion(lines: &mut [Line_], id: &str) -> Option<usize> {
    for (index, line) in lines.iter_mut().enumerate() {
        if let Line_::Tool {
            id: line_id,
            expanded,
            full,
            child_lines,
            ..
        } = line
        {
            if line_id == id {
                match (*expanded, *full) {
                    (false, _) => *expanded = true,
                    (true, false) => *full = true,
                    (true, true) => {
                        *expanded = false;
                        *full = false;
                    }
                }
                return Some(index);
            }
            if toggle_tool_expansion(child_lines, id).is_some() {
                return Some(index);
            }
        }
    }
    None
}

/// Toggle an expandable note — a thought, a task or job notification,
/// or a compaction's folded handover.
/// Only top-level rows carry ids (nested previews are not expandable),
/// so this does not recurse. Returns the index, for the same reason
/// [`toggle_tool_expansion`] does.
pub(crate) fn toggle_note_expansion(lines: &mut [Line_], id: &str) -> Option<usize> {
    lines.iter_mut().position(|line| match line {
        Line_::Thought {
            id: line_id,
            expanded,
            ..
        }
        | Line_::Task {
            id: line_id,
            expanded,
            ..
        }
        | Line_::Job {
            id: line_id,
            expanded,
            ..
        }
        | Line_::Note {
            id: line_id,
            expanded,
            ..
        } if line_id == id => {
            *expanded = !*expanded;
            true
        }
        _ => false,
    })
}

/// Where the run of tool calls a group hit-target names begins. A group
/// nested inside an agent's child timeline reports the top-level row
/// containing it — the entry the render cache has to rebuild.
pub(crate) fn tool_group_index(lines: &[Line_], group: &str) -> Option<usize> {
    lines.iter().position(|line| match line {
        Line_::Tool {
            id,
            group_id,
            kind: ToolKind::Tool,
            child_lines,
            ..
        } => {
            // The group's id is `{group_id}:{first call id}`, built by
            // `transcript_entry_at`; only the first call of a run can
            // spell it, which is exactly the row we want.
            group
                .strip_prefix(group_id.as_str())
                .and_then(|rest| rest.strip_prefix(':'))
                == Some(id.as_str())
                || tool_group_index(child_lines, group).is_some()
        }
        Line_::Tool { child_lines, .. } => tool_group_index(child_lines, group).is_some(),
        _ => false,
    })
}

fn session_lines_for_call_mut<'a>(
    lines: &'a mut [Line_],
    session_id: &str,
    call_id: &str,
) -> Option<&'a mut Vec<Line_>> {
    for line in lines {
        if let Line_::Tool {
            child_session_id,
            child_lines,
            ..
        } = line
        {
            if child_session_id.as_deref() == Some(session_id)
                && child_lines
                    .iter()
                    .any(|line| matches!(line, Line_::Tool { id, .. } if id == call_id))
            {
                return Some(child_lines);
            }
            if let Some(found) = session_lines_for_call_mut(child_lines, session_id, call_id) {
                return Some(found);
            }
        }
    }
    None
}

/// The newest row carrying this call id. Ids repeat across a long
/// transcript; an event is about the row that is still live, so every
/// lookup here runs newest-first.
fn newest_tool_index(lines: &[Line_], id: &str) -> Option<usize> {
    lines
        .iter()
        .rposition(|line| matches!(line, Line_::Tool { id: line_id, .. } if line_id == id))
}

fn newest_tool_index_where(
    lines: &[Line_],
    id: &str,
    live: impl Fn(ToolState) -> bool,
) -> Option<usize> {
    lines.iter().rposition(
        |line| matches!(line, Line_::Tool { id: line_id, state, .. } if line_id == id && live(*state)),
    )
}

fn newest_running_tool_index(lines: &[Line_], id: &str) -> Option<usize> {
    newest_tool_index_where(lines, id, |state| state == ToolState::Running)
}

/// The top-level index whose subtree owns this activity's parent call.
fn subagent_owner_index(
    lines: &[Line_],
    root_session_id: &str,
    activity: &ilar::subagent::SubagentActivity,
) -> Option<usize> {
    if activity.parent_session_id == root_session_id || root_session_id.is_empty() {
        return newest_tool_index(lines, &activity.parent_call_id);
    }
    (0..lines.len()).find(|index| {
        session_lines_for_call(
            std::slice::from_ref(&lines[*index]),
            &activity.parent_session_id,
            &activity.parent_call_id,
        )
    })
}

/// Whether any tool in this subtree hosts `session_id` and holds the
/// row for `call_id` — the read-only mirror of
/// `session_lines_for_call_mut`.
fn session_lines_for_call(lines: &[Line_], session_id: &str, call_id: &str) -> bool {
    lines.iter().any(|line| match line {
        Line_::Tool {
            child_session_id,
            child_lines,
            ..
        } => {
            (child_session_id.as_deref() == Some(session_id)
                && child_lines
                    .iter()
                    .any(|line| matches!(line, Line_::Tool { id, .. } if id == call_id)))
                || session_lines_for_call(child_lines, session_id, call_id)
        }
        _ => false,
    })
}

/// Fold a subagent's event into the child timeline under its parent
/// tool row. Returns the top-level line index that changed, or `None`
/// when the parent row has not arrived yet (the caller buffers).
pub(crate) fn apply_subagent_activity(
    lines: &mut [Line_],
    root_session_id: &str,
    activity: &ilar::subagent::SubagentActivity,
) -> Option<usize> {
    let index = subagent_owner_index(lines, root_session_id, activity)?;
    let direct = activity.parent_session_id == root_session_id || root_session_id.is_empty();
    let subtree = std::slice::from_mut(&mut lines[index]);
    // The list the parent call lives in: the top level itself when the
    // activity belongs to this session, otherwise the child timeline of
    // whichever nested agent hosts it.
    let owner = if direct {
        subtree
    } else {
        session_lines_for_call_mut(
            subtree,
            &activity.parent_session_id,
            &activity.parent_call_id,
        )?
        .as_mut_slice()
    };
    let call_index = newest_tool_index(owner, &activity.parent_call_id)?;
    // A call that has a child IS a subagent call, whatever tool made it.
    // `task` says so up front through SubagentConfigured; `task_message`
    // only finds out by resuming one, so the first sign of a child is
    // what turns the row into an agent — otherwise it renders as a
    // plain tool and hides the very work it started.
    if let Some(Line_::Tool { kind, .. }) = owner.get_mut(call_index)
        && matches!(kind, ToolKind::Tool)
        && !activity.agent.is_empty()
    {
        *kind = ToolKind::Agent {
            name: activity.agent.clone(),
            model: None,
        };
    }
    // The model the child actually runs, from its own steps: a call names
    // one only when it chooses, and a resume never does — the row read
    // as though the task had lost the model it was started with.
    if let LoopEvent::StepComplete { model: ran, .. } = &activity.event
        && let Some(Line_::Tool {
            kind: ToolKind::Agent { model, .. },
            ..
        }) = owner.get_mut(call_index)
        && model.as_deref() != Some(ran.as_str())
    {
        *model = Some(ran.clone());
    }
    let Line_::Tool {
        state,
        child_lines,
        child_group,
        child_running,
        child_session_id,
        ..
    } = &mut owner[call_index]
    else {
        return None;
    };
    *child_session_id = Some(activity.child_session_id.clone());
    *child_running = !matches!(activity.event, LoopEvent::TurnDone { .. });
    // A call that already returned — a background task's started note —
    // said nothing about how the work would go, so the child's ending
    // is the row's. A call still open is left alone: its own result
    // settles it, and `finish_tool_row` only finds rows still open.
    if let LoopEvent::TurnDone { outcome } = &activity.event
        && matches!(state, ToolState::Succeeded | ToolState::Failed)
    {
        *state = if matches!(outcome, TurnOutcome::Completed) {
            ToolState::Succeeded
        } else {
            ToolState::Failed
        };
    }
    // The inner index is the focus view's concern; here the owner
    // row's own index (returned below) is the dirty extent.
    let _ = apply_child_loop_event(
        child_lines,
        child_group,
        &activity.parent_call_id,
        &activity.event,
    );
    if !*child_running {
        // The child is done; its row keeps a digest, its log keeps
        // the rest.
        squash_finished_child(child_lines);
    }
    Some(index)
}

// ---------------------------------------------------------------------
// Loop events applied to a transcript model. Both the session
// transcript (app.rs) and the nested timeline under an agent row match
// the same `LoopEvent`, so the edits themselves live here once — only
// the surrounding side effects (status text, notices, stream
// accounting) belong to the session. Each helper returns the lowest
// line index whose rendering changed, which is what the render cache
// needs to narrow its rebuild.
// ---------------------------------------------------------------------

/// Grow the last assistant reply, or start one, stamped now.
pub(crate) fn append_text_delta(lines: &mut Vec<Line_>, text: &str) -> usize {
    match lines.last_mut() {
        Some(Line_::Assistant { text: current, .. }) => current.push_str(text),
        _ => lines.push(Line_::Assistant {
            text: text.to_string(),
            at: Some(chrono::Local::now()),
        }),
    }
    lines.len() - 1
}

/// Grow the open thought by `delta` — bounded to a tail, so a model
/// that reasons for an hour does not carry an hour of text — or open
/// one with `id` (empty for nested previews, which are not expandable).
pub(crate) fn append_thought_delta(
    lines: &mut Vec<Line_>,
    delta: &str,
    id: impl FnOnce() -> String,
) -> usize {
    match lines.last_mut() {
        Some(Line_::Thought {
            text,
            complete: false,
            ..
        }) => append_thought_tail(text, delta),
        _ => {
            let mut text = String::new();
            append_thought_tail(&mut text, delta);
            lines.push(Line_::Thought {
                id: id(),
                text,
                complete: false,
                expanded: false,
            });
        }
    }
    lines.len() - 1
}

/// Note that reasoning is under way without keeping the text: nested
/// previews show that a child is thinking, not what about.
fn open_placeholder_thought(lines: &mut Vec<Line_>, title: &str) -> usize {
    if !matches!(
        lines.last(),
        Some(Line_::Thought {
            complete: false,
            ..
        })
    ) {
        lines.push(Line_::Thought {
            id: String::new(),
            text: title.into(),
            complete: false,
            expanded: false,
        });
    }
    lines.len() - 1
}

/// Close the newest open thought: its phase ended.
pub(crate) fn complete_open_thought(lines: &mut [Line_]) -> Option<usize> {
    let index = lines.iter().rposition(|line| {
        matches!(
            line,
            Line_::Thought {
                complete: false,
                ..
            }
        )
    })?;
    if let Line_::Thought { complete, .. } = &mut lines[index] {
        *complete = true;
    }
    Some(index)
}

/// A fresh running tool row.
/// What a caller already knows about a tool row when it mints one.
///
/// The live path knows nothing but the call's identity and learns the
/// rest from later events; the restore path has the whole call in hand
/// and used to spell the seventeen-field variant out itself, which is
/// how the two drifted over what a fresh row even is.
#[derive(Default)]
pub(crate) struct ToolSeed {
    pub(crate) kind: ToolKind,
    pub(crate) arguments: String,
    pub(crate) argument_detail: String,
    pub(crate) diff: Vec<diff::DiffLine>,
}

fn new_tool_row(id: &str, group_id: String, name: &str) -> Line_ {
    new_seeded_tool_row(id, group_id, name, ToolSeed::default())
}

/// The one place a tool row is born. Everything not in the seed is a
/// default that both paths share by construction.
pub(crate) fn new_seeded_tool_row(id: &str, group_id: String, name: &str, seed: ToolSeed) -> Line_ {
    Line_::Tool {
        id: id.to_string(),
        group_id,
        name: name.to_string(),
        kind: seed.kind,
        arguments: seed.arguments,
        argument_detail: seed.argument_detail,
        diff: seed.diff,
        tail: String::new(),
        result: None,
        state: ToolState::Running,
        progress: ToolProgress::None,
        expanded: false,
        full: false,
        child_lines: Vec::new(),
        child_group: 0,
        child_running: false,
        child_session_id: None,
    }
}

pub(crate) fn push_tool_row(
    lines: &mut Vec<Line_>,
    id: &str,
    group_id: String,
    name: &str,
) -> usize {
    lines.push(new_tool_row(id, group_id, name));
    lines.len() - 1
}

pub(crate) fn set_tool_arguments(lines: &mut [Line_], id: &str, arguments: &str) -> Option<usize> {
    let index = newest_tool_index(lines, id)?;
    let Line_::Tool {
        arguments: current, ..
    } = &mut lines[index]
    else {
        return None;
    };
    *current = arguments.to_string();
    Some(index)
}

pub(crate) fn note_tool_input_progress(
    lines: &mut [Line_],
    id: &str,
    received_bytes: u64,
    last_data: std::time::Instant,
) -> Option<usize> {
    let index = newest_running_tool_index(lines, id)?;
    let Line_::Tool { progress, .. } = &mut lines[index] else {
        return None;
    };
    // Bytes still arriving is the least of what a row can say: once it
    // is queued or executing, that is the news.
    if matches!(
        progress,
        ToolProgress::Queued | ToolProgress::Executing { .. }
    ) {
        return None;
    }
    *progress = ToolProgress::Receiving {
        received_bytes,
        last_data,
    };
    Some(index)
}

pub(crate) fn complete_tool_input(lines: &mut [Line_], id: &str, arguments: &str) -> Option<usize> {
    let index = newest_running_tool_index(lines, id)?;
    let Line_::Tool {
        name,
        progress,
        argument_detail,
        diff,
        ..
    } = &mut lines[index]
    else {
        return None;
    };
    *progress = ToolProgress::Queued;
    *argument_detail = bounded_detail(arguments);
    *diff = diff::tool_diff(name, arguments);
    Some(index)
}

pub(crate) fn configure_subagent_row(
    lines: &mut [Line_],
    id: &str,
    agent: &str,
    model: &Option<String>,
    description: &str,
) -> Option<usize> {
    let index = newest_tool_index(lines, id)?;
    let Line_::Tool {
        kind, arguments, ..
    } = &mut lines[index]
    else {
        return None;
    };
    *kind = ToolKind::Agent {
        name: agent.to_string(),
        model: model.clone(),
    };
    *arguments = description.to_string();
    Some(index)
}

pub(crate) fn start_tool_execution(
    lines: &mut [Line_],
    id: &str,
    received_bytes: u64,
    started: std::time::Instant,
) -> Option<usize> {
    let index = newest_running_tool_index(lines, id)?;
    let Line_::Tool { progress, .. } = &mut lines[index] else {
        return None;
    };
    *progress = ToolProgress::Executing {
        received_bytes,
        started,
    };
    Some(index)
}

pub(crate) fn complete_tool_execution(lines: &mut [Line_], id: &str) -> Option<usize> {
    let index = newest_running_tool_index(lines, id)?;
    let Line_::Tool {
        state, progress, ..
    } = &mut lines[index]
    else {
        return None;
    };
    *state = ToolState::Complete;
    *progress = ToolProgress::None;
    Some(index)
}

pub(crate) fn set_tool_tail(lines: &mut [Line_], id: &str, tail: &str) -> Option<usize> {
    let index = newest_running_tool_index(lines, id)?;
    let Line_::Tool { tail: current, .. } = &mut lines[index] else {
        return None;
    };
    *current = tail.to_string();
    Some(index)
}

/// The most of a tool result a row keeps, in chars of the raw (tabs
/// unexpanded) representation, marker included. `bounded_detail`'s
/// 16 KiB stays the *streaming* bound — the publish site in
/// `ilar::agent::turn` still cuts there before the event goes out —
/// but the row itself keeps whatever it is handed up to this memory
/// cap, so a restored result read whole from the log stays readable
/// behind the full toggle instead of being destroyed on arrival.
/// Rendering stays bounded regardless: collapsed views cut source
/// lines before wrapping, and the full view is an explicit toggle.
pub(crate) const MAX_KEPT_RESULT_CHARS: usize = ilar::text::MAX_RESULT_CHARS;

/// [`crate::text::bounded_detail`], at the keep-cap instead of the
/// 16 KiB display cut: the same control-character filter and the same
/// marker, cut on the raw representation first and tabs expanded per
/// line after, so text under the old cap comes out byte-identical to
/// what `bounded_detail` produced. The input must already be redacted
/// — this keeps *more* of it, never something the smaller bound hid.
pub(crate) fn kept_result_detail(text: &str) -> String {
    let mut kept: String = text
        .chars()
        .filter(|character| matches!(character, '\n' | '\t') || !character.is_control())
        .take(MAX_KEPT_RESULT_CHARS + 1)
        .collect();
    if kept.chars().count() > MAX_KEPT_RESULT_CHARS {
        let marker = ilar::text::DETAIL_TRUNCATED;
        let cut = MAX_KEPT_RESULT_CHARS.saturating_sub(marker.chars().count());
        kept = kept.chars().take(cut).collect();
        kept.push_str(marker);
    }
    kept.lines().map(safe_text).collect::<Vec<_>>().join("\n")
}

/// Settle the newest still-open row for this call. `None` means the
/// result belongs to no row we have.
pub(crate) fn finish_tool_row(
    lines: &mut [Line_],
    id: &str,
    is_error: bool,
    result: &str,
    child_session_id: &Option<String>,
) -> Option<usize> {
    let index = newest_tool_index_where(lines, id, |state| {
        matches!(state, ToolState::Running | ToolState::Complete)
    })?;
    let Line_::Tool {
        state,
        progress,
        result: current,
        child_session_id: current_child,
        ..
    } = &mut lines[index]
    else {
        return None;
    };
    *state = if is_error {
        ToolState::Failed
    } else {
        ToolState::Succeeded
    };
    *progress = ToolProgress::None;
    *current = Some(kept_result_detail(result));
    *current_child = child_session_id.clone();
    Some(index)
}

/// Streaming thoughts that will never finish: whatever arrived is a
/// fragment of a sentence, and keeping it would read as content.
pub(crate) fn prune_incomplete_thoughts(lines: &mut Vec<Line_>) -> Option<usize> {
    let first = lines.iter().position(|line| {
        matches!(
            line,
            Line_::Thought {
                complete: false,
                ..
            }
        )
    })?;
    lines.retain(|line| {
        !matches!(
            line,
            Line_::Thought {
                complete: false,
                ..
            }
        )
    });
    Some(first)
}

/// Returns the lowest line index whose content may have changed, or
/// `None` when nothing did — every helper already knows its row, and
/// the focus view's cache re-rendered the whole child transcript per
/// event for want of this answer.
pub(crate) fn apply_child_loop_event(
    lines: &mut Vec<Line_>,
    group: &mut u64,
    scope: &str,
    event: &LoopEvent,
) -> Option<usize> {
    match event {
        // A parent's task_message, delivered — shown when the child
        // actually saw it, like the root's own steers.
        LoopEvent::Steered { text, images } => {
            lines.push(Line_::User {
                text: user_text_with_images(text, images),
                at: Some(chrono::Local::now()),
            });
            Some(lines.len() - 1)
        }
        LoopEvent::TextDelta(text) => Some(append_text_delta(lines, text)),
        LoopEvent::ThinkingDelta(_) => Some(open_placeholder_thought(lines, "reasoning")),
        LoopEvent::ReasoningSummaryDelta(summary) => {
            Some(append_thought_delta(lines, summary, String::new))
        }
        LoopEvent::ReasoningSummaryCompleted => complete_open_thought(lines),
        LoopEvent::ToolStarted { id, name } => {
            Some(push_tool_row(lines, id, format!("{scope}:{group}"), name))
        }
        LoopEvent::ToolArguments { id, arguments } => set_tool_arguments(lines, id, arguments),
        LoopEvent::ToolInputProgress {
            id,
            received_bytes,
            last_data,
        } => note_tool_input_progress(lines, id, *received_bytes, *last_data),
        LoopEvent::ToolInputComplete { id, arguments } => complete_tool_input(lines, id, arguments),
        LoopEvent::SubagentConfigured {
            id,
            description,
            agent,
            model,
        } => configure_subagent_row(lines, id, agent, model, description),
        LoopEvent::ToolExecutionStarted {
            id,
            received_bytes,
            started,
        } => start_tool_execution(lines, id, *received_bytes, *started),
        LoopEvent::ToolExecutionCompleted { id } => complete_tool_execution(lines, id),
        LoopEvent::ToolOutputTail { id, tail } => set_tool_tail(lines, id, tail),
        LoopEvent::ToolFinished {
            id,
            name,
            is_error,
            result,
            child_session_id,
        } => {
            // A finish for a call this timeline never saw: the view
            // opened mid-step, after the start had already streamed
            // past it. A row born finished beats a result that never
            // appears.
            let born = if newest_tool_index(lines, id).is_none() {
                Some(push_tool_row(lines, id, format!("{scope}:{group}"), name))
            } else {
                None
            };
            let finished = finish_tool_row(lines, id, *is_error, result, child_session_id);
            match (born, finished) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (touched, None) | (None, touched) => touched,
            }
        }
        LoopEvent::StepComplete { .. } => {
            *group = group.saturating_add(1);
            None
        }
        LoopEvent::TurnDone { outcome } => {
            prune_incomplete_thoughts(lines);
            if *outcome != TurnOutcome::Completed {
                mark_running_tools_failed(lines);
            }
            // Both walk the whole list; the extent is unknown.
            Some(0)
        }
        // The same row the root's live path pushes and replay leads
        // with; dropping it left a mid-run child compaction invisible
        // until the session was reopened.
        LoopEvent::Compacted { summary, .. } => {
            lines.push(Line_::System(format!("transcript compacted\n{summary}")));
            Some(lines.len() - 1)
        }
        // A child runs without recall.
        LoopEvent::TurnStarted
        | LoopEvent::MemoryRecalled { .. }
        | LoopEvent::ProviderRetry { .. }
        | LoopEvent::StepInterrupted { .. } => None,
    }
}

fn mark_running_tools_failed(lines: &mut [Line_]) {
    for line in lines {
        if let Line_::Tool {
            state, child_lines, ..
        } = line
        {
            if matches!(*state, ToolState::Running | ToolState::Complete) {
                *state = ToolState::Failed;
            }
            mark_running_tools_failed(child_lines);
        }
    }
}

fn transcript_entry_animated(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::Item(item) => tool_is_active(item),
        TranscriptEntry::ToolGroup { calls, .. } => calls.iter().any(tool_is_active),
    }
}

fn tool_is_active(line: &Line_) -> bool {
    matches!(
        line,
        Line_::Tool {
            state: ToolState::Running | ToolState::Complete,
            ..
        } | Line_::Tool {
            child_running: true,
            ..
        }
    )
}

fn tool_has_failed(line: &Line_) -> bool {
    matches!(
        line,
        Line_::Tool {
            state: ToolState::Failed,
            ..
        }
    )
}

/// What a collapsed group still shows: what is still happening, and
/// what went wrong *with something to say about it*. A failure folded
/// behind "3 calls · 1 failed" is the one row the reader wanted — but
/// an abort marks every unfinished row failed with no result at all,
/// and ten of those pinned open say nothing the header does not.
fn tool_survives_collapse(line: &Line_) -> bool {
    if tool_is_active(line) {
        return true;
    }
    matches!(
        line,
        Line_::Tool { state, result, .. } if failure_note(*state, result.as_deref()).is_some()
    )
}

/// The first non-blank line of a failed call's error, for the row's own
/// details: the `×` and the arguments alone put the reason a click away.
/// Bounded here rather than at the row's width, so a 16 KiB one-line
/// error is not re-scanned whole on every frame.
fn failure_note(state: ToolState, result: Option<&str>) -> Option<String> {
    const MAX_NOTE_CHARS: usize = 200;
    if state != ToolState::Failed {
        return None;
    }
    let first = result?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(ilar::text::truncate_chars_ellipsis(first, MAX_NOTE_CHARS))
}

/// The same note, with the prefix the row's own columns already show
/// cut off: every tool error reads `tool: …` or `tool path: …`, and
/// `read ▸ missing.rs · read missing.rs: no such file` says it twice.
fn row_failure_note(name: &str, state: ToolState, result: Option<&str>) -> Option<String> {
    let note = failure_note(state, result)?;
    let trimmed = match note.strip_prefix(name) {
        Some(rest) => rest.split_once(": ").map(|(_, message)| message),
        None => None,
    };
    Some(trimmed.unwrap_or(&note).to_string())
}

/// An entry's rows, rendered from scratch. The cached renderer calls
/// [`entry_rows`] directly so it can hand down what it already drew.
pub(crate) fn transcript_entry_rows(
    entry: &TranscriptEntry,
    expanded_groups: &std::collections::HashSet<String>,
    width: u16,
    now: std::time::Instant,
    activity_started: std::time::Instant,
    nested: bool,
) -> Vec<TranscriptRow> {
    entry_rows(
        entry,
        expanded_groups,
        width,
        now,
        activity_started,
        nested,
        &mut EntryMemo::default(),
    )
    .into_vec()
}

#[allow(clippy::too_many_arguments)]
fn entry_rows(
    entry: &TranscriptEntry,
    expanded_groups: &std::collections::HashSet<String>,
    width: u16,
    now: std::time::Instant,
    activity_started: std::time::Instant,
    nested: bool,
    children: &mut EntryMemo,
) -> EntryRows {
    match entry {
        TranscriptEntry::Item(item) => match *item {
            Line_::Assistant { text, at } => reply_rows(text, *at, width, &mut children.reply),
            tool @ Line_::Tool { .. } => tool_entry_rows(
                tool,
                expanded_groups,
                width,
                now,
                activity_started,
                0,
                None,
                0,
                children,
            ),
            item => {
                // Expandable thoughts get a click target on their header
                // row — and while collapsed, on every preview row and
                // the "click to expand" hint, since that is where the
                // eye (and the pointer) lands. Expanded, the body stays
                // bare so a stray click cannot collapse a wall of text.
                let (thought_target, whole_preview) = match item {
                    Line_::Thought { id, expanded, .. } if !id.is_empty() => {
                        (Some(TranscriptHitTarget::Thought(id.clone())), !*expanded)
                    }
                    // A one-line Task/Job draws no disclosure — there
                    // is no body behind the headline — so it takes no
                    // click target either: an underline whose toggle
                    // does nothing is a hover lie.
                    Line_::Task {
                        id, text, expanded, ..
                    }
                    | Line_::Job {
                        id, text, expanded, ..
                    }
                    | Line_::Note {
                        id, text, expanded, ..
                    } if !id.is_empty() && safe_lines(text).len() > 1 => {
                        (Some(TranscriptHitTarget::Thought(id.clone())), !*expanded)
                    }
                    _ => (None, false),
                };
                let mut first_line = true;
                transcript_entry_lines(item, width, now, activity_started)
                    .into_iter()
                    .flat_map(|line| wrap_entry_line(line, width as usize))
                    .map(|line| {
                        let first = std::mem::take(&mut first_line);
                        let target = if first || whole_preview {
                            thought_target.clone()
                        } else {
                            None
                        };
                        TranscriptRow { line, target }
                    })
                    .collect::<Vec<_>>()
                    .into()
            }
        },
        TranscriptEntry::ToolGroup {
            id,
            calls,
            expanded,
            child,
        } => {
            let running = calls.iter().filter(|call| tool_is_active(call)).count();
            let failed = calls.iter().filter(|call| tool_has_failed(call)).count();
            let show_hierarchy = width >= 64;
            let group_indent = if *child && show_hierarchy && !nested {
                2
            } else {
                0
            };
            let called: Vec<String> = calls
                .iter()
                .filter_map(|call| match call {
                    Line_::Tool { name, kind, .. } => Some(display_name(name, kind)),
                    _ => None,
                })
                .collect();
            let mut header = tool_group_line(
                calls.len(),
                &called,
                running,
                failed,
                *expanded,
                width.saturating_sub(group_indent as u16),
            );
            if group_indent > 0 {
                let mut spans = vec![Span::styled(
                    hierarchy_prefix(group_indent, "└─"),
                    Style::default().fg(theme::BORDER),
                )];
                spans.append(&mut header.spans);
                header = Line::from(spans);
            }
            let mut rows = EntryRows::from(vec![TranscriptRow {
                line: header,
                target: Some(TranscriptHitTarget::ToolGroup(id.clone())),
            }]);
            let visible = calls
                .iter()
                .filter(|call| *expanded || tool_survives_collapse(call))
                .collect::<Vec<_>>();
            let visible_count = visible.len();
            // Siblings align to their widest name — the exact padding
            // alignment needs, not a fixed safe column.
            let name_column = visible
                .iter()
                .filter_map(|call| match call {
                    Line_::Tool { name, kind, .. } => {
                        Some(UnicodeWidthStr::width(display_name(name, kind).as_str()))
                    }
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            for (index, call) in visible.into_iter().enumerate() {
                let branch = show_hierarchy.then_some(if index + 1 == visible_count {
                    "└─"
                } else {
                    "├─"
                });
                let call_indent = if show_hierarchy { group_indent + 2 } else { 0 };
                rows.append(tool_entry_rows(
                    call,
                    expanded_groups,
                    width,
                    now,
                    activity_started,
                    call_indent,
                    branch,
                    name_column,
                    children,
                ));
            }
            rows
        }
    }
}

fn tool_group_line(
    calls: usize,
    names: &[String],
    running: usize,
    failed: usize,
    expanded: bool,
    width: u16,
) -> Line<'static> {
    let disclosure = if expanded { "▾" } else { "▸" };
    // What was called, not just how many: `3 calls ✓` collapsed the one
    // thing a reader wants from a folded group. Behind the state, so a
    // narrow row loses the names rather than losing what happened.
    let named = tool_names_summary(names);
    let (status, icon, color) = if running > 0 {
        (
            format!("{running} running · {}{named}", call_count(calls)),
            "◐",
            TOOL_ACTIVE,
        )
    } else if failed > 0 {
        (
            format!("{} · {failed} failed{named}", call_count(calls)),
            "×",
            ERROR,
        )
    } else {
        // A tool group that worked is scaffolding, not news: there is one
        // under every thought. Green on all of them is green that cannot
        // also mean "this one succeeded".
        (format!("{}{named}", call_count(calls)), "✓", MUTED)
    };
    let text = truncate_display(
        &format!("tools {disclosure} {status} {icon}"),
        width as usize,
        Truncation::Right,
    );
    Line::from(Span::styled(text, Style::default().fg(color)))
}

fn call_count(calls: usize) -> String {
    format!("{calls} {}", if calls == 1 { "call" } else { "calls" })
}

/// The distinct tools a group called, in the order they were called,
/// with a count where one repeats: ` · read ×3, grep, bash`. Empty
/// when there is nothing to name, so the caller can append it blind.
fn tool_names_summary(names: &[String]) -> String {
    let mut distinct: Vec<(&str, usize)> = Vec::new();
    for name in names {
        match distinct.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, count)) => *count += 1,
            None => distinct.push((name, 1)),
        }
    }
    if distinct.is_empty() {
        return String::new();
    }
    let listed = distinct
        .into_iter()
        .map(|(name, count)| {
            if count == 1 {
                name.to_string()
            } else {
                format!("{name} ×{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(" · {listed}")
}

#[allow(clippy::too_many_arguments)]
fn tool_entry_rows(
    entry: &Line_,
    expanded_groups: &std::collections::HashSet<String>,
    width: u16,
    now: std::time::Instant,
    activity_started: std::time::Instant,
    indent: usize,
    branch: Option<&str>,
    name_column: usize,
    children: &mut EntryMemo,
) -> EntryRows {
    let indent = indent.min(width as usize);
    let Line_::Tool {
        id,
        name,
        kind,
        arguments,
        argument_detail,
        diff,
        tail,
        result,
        state,
        progress,
        expanded,
        full,
        child_lines,
        child_running,
        ..
    } = entry
    else {
        return EntryRows::default();
    };
    let display_state = if *child_running {
        ToolState::Running
    } else {
        *state
    };
    // The error rides in the details, after the arguments: a failed row
    // says what went wrong without being opened.
    let arguments: std::borrow::Cow<'_, str> =
        match row_failure_note(name, display_state, result.as_deref()) {
            Some(note) if arguments.is_empty() => note.into(),
            Some(note) => format!("{arguments} · {note}").into(),
            None => arguments.as_str().into(),
        };
    let line = tool_line_with_disclosure(
        name,
        kind,
        &arguments,
        display_state,
        width.saturating_sub(indent as u16),
        now.saturating_duration_since(activity_started),
        *progress,
        now,
        *expanded,
        *full,
        name_column,
    );
    let mut spans = branch
        .map(|branch| {
            vec![Span::styled(
                hierarchy_prefix(indent, branch),
                Style::default().fg(theme::BORDER),
            )]
        })
        .unwrap_or_default();
    spans.extend(line.spans);
    let mut rows = EntryRows::from(vec![TranscriptRow {
        line: Line::from(spans),
        target: Some(TranscriptHitTarget::Tool(id.clone())),
    }]);
    if *expanded {
        // A truncated block's "… more" row advances the expansion,
        // exactly like clicking the header again.
        let more = Some(TranscriptHitTarget::Tool(id.clone()));
        if diff.is_empty() {
            rows.extend(tool_detail_rows(
                "args",
                argument_detail,
                width,
                indent + 4,
                if *full { usize::MAX } else { 4 },
                false,
                more.clone(),
            ));
        } else {
            rows.extend(tool_diff_rows(
                diff,
                diff_label(name, result.as_deref()),
                width,
                indent + 4,
                if *full { usize::MAX } else { 8 },
                more.clone(),
            ));
        }
        if *state == ToolState::Running && !tail.is_empty() {
            rows.extend(tool_detail_rows(
                "tail",
                tail,
                width,
                indent + 4,
                if *full { usize::MAX } else { 6 },
                false,
                more.clone(),
            ));
        }
        if matches!(kind, ToolKind::Tool) || child_lines.is_empty() || *state == ToolState::Failed {
            rows.extend(tool_detail_rows(
                "result",
                // A settled row with nothing recorded did not "pend":
                // the turn ended before the tool returned.
                result.as_deref().unwrap_or(if *state == ToolState::Failed {
                    "no result recorded — the turn ended before the tool returned"
                } else {
                    "pending"
                }),
                width,
                indent + 4,
                if *full { usize::MAX } else { 8 },
                *state == ToolState::Failed,
                more,
            ));
        }
    }
    if matches!(kind, ToolKind::Agent { .. })
        && (*expanded
            || *child_running
            || matches!(*state, ToolState::Running | ToolState::Complete))
    {
        let nested_indent = if width >= 64 {
            (indent + 4).min(width as usize)
        } else {
            0
        };
        rows.share(children.child_rows(id, tool_is_active(entry), || {
            // The expanded case renders the child lines where they are:
            // an expanded agent's timeline is the largest thing in the
            // transcript, and cloning it per frame was pure waste.
            let preview = (!*expanded).then(|| agent_live_preview(child_lines));
            let visible: &[Line_] = preview.as_deref().unwrap_or(child_lines);
            let entries = transcript_entries(visible, expanded_groups);
            let entry_count = entries.len();
            let mut child_rows = Vec::new();
            for (index, child) in entries.into_iter().enumerate() {
                let last = index + 1 == entry_count;
                let rendered = transcript_entry_rows(
                    &child,
                    expanded_groups,
                    width.saturating_sub(nested_indent as u16),
                    now,
                    activity_started,
                    true,
                );
                child_rows.extend(rendered.into_iter().enumerate().map(|(row_index, row)| {
                    let branch = if row_index == 0 {
                        if last { "└─" } else { "├─" }
                    } else if last {
                        "  "
                    } else {
                        "│ "
                    };
                    indent_transcript_row(row, nested_indent, branch)
                }));
            }
            child_rows
        }));
    }
    rows
}

/// Last couple of lines of a streaming child reply — enough to see it is
/// alive without flooding the parent transcript; the full reply is one
/// expansion away (and the parent distills it anyway).
fn preview_tail(text: &str) -> String {
    const PREVIEW_LINES: usize = 2;
    const PREVIEW_CHARS: usize = 240;
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let tail_start = lines.len().saturating_sub(PREVIEW_LINES);
    let joined = lines[tail_start..].join("\n");
    let tail = ilar::text::tail_str(&joined, PREVIEW_CHARS);
    if tail_start > 0 || tail.len() < text.trim().len() {
        format!("… {tail}")
    } else {
        tail.to_string()
    }
}

/// How much of a finished child's timeline the row keeps inline:
/// enough head to say what was asked, enough tail for the collapsed
/// preview and the ending. The full history lives in the child's log,
/// one click away in the focus view — without this bound every
/// delegation retains its whole nested transcript in RAM for the
/// session's life.
pub(crate) const SQUASHED_CHILD_HEAD: usize = 8;
pub(crate) const SQUASHED_CHILD_TAIL: usize = 24;

/// Squash a finished child's folded timeline to a bounded digest.
/// A child resumed later simply accrues new lines behind the digest
/// until its next `TurnDone` squashes again.
pub(crate) fn squash_finished_child(lines: &mut Vec<Line_>) {
    let cap = SQUASHED_CHILD_HEAD + SQUASHED_CHILD_TAIL;
    // `+ 1`: replacing lines with a marker must shrink, not pad.
    if lines.len() <= cap + 1 {
        return;
    }
    let tail = lines.split_off(lines.len() - SQUASHED_CHILD_TAIL);
    let middle = lines.split_off(SQUASHED_CHILD_HEAD);
    // Live anchors survive the fold: a background grandchild's row is
    // where its future events attach (the lookup is by call id within
    // this Vec), and folding it would strand those events in the
    // retry queue forever.
    let (live, folded): (Vec<Line_>, Vec<Line_>) = middle.into_iter().partition(tool_is_active);
    if !folded.is_empty() {
        lines.push(Line_::System(format!(
            "… {} folded — the focus view has the full timeline",
            ilar::text::plural(folded.len(), "line")
        )));
    }
    lines.extend(live);
    lines.extend(tail);
    lines.shrink_to_fit();
}

/// What a result keeps once its row sits behind a compaction cut.
/// The head, not the tail: the first lines of a result say what the
/// tool found; the diagnosis-at-the-end rule is for live failures,
/// which compaction never touches.
pub(crate) const SHED_RESULT_CHARS: usize = 2 * 1024;

/// Strip the heavy payloads — kept results, diffs, tails, argument
/// detail, child timelines — from rows the model itself no longer
/// remembers. The rows stay: the shape of the history is cheap, its
/// payloads are what grow without bound.
pub(crate) fn shed_payloads(lines: &mut [Line_]) {
    for line in lines {
        let Line_::Tool {
            argument_detail,
            diff,
            tail,
            result,
            child_lines,
            child_running,
            ..
        } = line
        else {
            continue;
        };
        *argument_detail = String::new();
        *diff = Vec::new();
        *tail = String::new();
        if let Some(kept) = result
            && kept.chars().count() > SHED_RESULT_CHARS
        {
            let marker = "\n… [trimmed after compaction]";
            *kept = kept
                .chars()
                .take(SHED_RESULT_CHARS)
                .chain(marker.chars())
                .collect();
        }
        // A child still streaming keeps its timeline whole; its own
        // TurnDone squashes it.
        if !*child_running {
            squash_finished_child(child_lines);
            shed_payloads(child_lines);
        }
    }
}

fn agent_live_preview(lines: &[Line_]) -> Vec<Line_> {
    let mut preview = if let Some(Line_::Assistant { text, .. }) = lines.last() {
        vec![Line_::assistant(preview_tail(text))]
    } else {
        lines
            .iter()
            .rfind(|line| matches!(line, Line_::Thought { .. }))
            .cloned()
            .into_iter()
            .collect::<Vec<_>>()
    };
    preview.extend(lines.iter().filter(|line| tool_is_active(line)).cloned());
    if preview.is_empty() {
        preview.push(Line_::System("thinking…".into()));
    }
    preview
}

fn indent_transcript_row(mut row: TranscriptRow, indent: usize, branch: &str) -> TranscriptRow {
    let mut spans = vec![Span::styled(
        hierarchy_prefix(indent, branch),
        Style::default().fg(theme::BORDER),
    )];
    spans.append(&mut row.line.spans);
    row.line = Line::from(spans);
    row
}

fn hierarchy_prefix(indent: usize, branch: &str) -> String {
    if indent < 2 {
        return " ".repeat(indent);
    }
    format!("{}{branch}", " ".repeat(indent - 2))
}

/// Indent/label/content column split shared by the labeled detail rows.
struct DetailLayout {
    indent: usize,
    label_width: usize,
    content_width: usize,
}

fn detail_layout(width: usize, indent: usize) -> DetailLayout {
    let indent = indent.min(width.saturating_sub(1));
    let remaining = width - indent;
    let label_width = 8usize.min(remaining.saturating_sub(1));
    DetailLayout {
        indent,
        label_width,
        content_width: remaining.saturating_sub(label_width).max(1),
    }
}

/// Carry a row's tint to the edge of its column. A band that stops at the
/// last character reads as a highlighter pen; one that reaches the margin
/// reads as a surface, which is the whole point of having one.
fn pad_background(
    mut line: Line<'static>,
    width: usize,
    background: Option<ratatui::style::Color>,
) -> Line<'static> {
    let Some(background) = background else {
        return line;
    };
    let padding = width.saturating_sub(line.width());
    if padding > 0 {
        line.spans.push(Span::styled(
            " ".repeat(padding),
            Style::default().bg(background),
        ));
    }
    line
}

#[allow(clippy::too_many_arguments)]
fn labeled_rows(
    label: &str,
    mut content: Vec<Line<'static>>,
    layout: &DetailLayout,
    limit: usize,
    // Content dropped before wrapping: the rows handed in are all there
    // are to show, but they are not all there is — so the block still
    // earns its "… more".
    cut: bool,
    error: bool,
    more_target: Option<TranscriptHitTarget>,
) -> Vec<TranscriptRow> {
    let truncated = cut || content.len() > limit;
    content.truncate(limit);
    if truncated && let Some(last) = content.last_mut() {
        *last = Line::styled(
            truncate_display("… more", layout.content_width, Truncation::Right),
            Style::default().fg(MUTED),
        );
    }
    if content.is_empty() {
        content.push(Line::default());
    }
    let last_index = content.len() - 1;
    let label_width = layout.label_width;
    let label_style = Style::default().fg(if error { ERROR } else { MUTED });
    content
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            // The "… more" row takes the click that reveals the rest.
            let target = (truncated && index == last_index)
                .then(|| more_target.clone())
                .flatten();
            let mut spans = vec![
                Span::raw(" ".repeat(layout.indent)),
                Span::styled(
                    if index == 0 {
                        format!(
                            "{:<label_width$}",
                            truncate_display(label, label_width, Truncation::Right)
                        )
                    } else {
                        " ".repeat(label_width)
                    },
                    label_style,
                ),
            ];
            spans.append(&mut line.spans);
            TranscriptRow {
                line: Line::from(spans),
                target,
            }
        })
        .collect()
}

fn tool_detail_rows(
    label: &str,
    text: &str,
    width: u16,
    indent: usize,
    limit: usize,
    error: bool,
    more_target: Option<TranscriptHitTarget>,
) -> Vec<TranscriptRow> {
    let width = width as usize;
    if width == 0 {
        return vec![TranscriptRow {
            line: Line::default(),
            target: None,
        }];
    }
    let layout = detail_layout(width, indent);
    let (source, cut) = detail_source_lines(text.lines(), limit, layout.content_width);
    let content = source
        .into_iter()
        .flat_map(|line| wrap_styled_line(Line::raw(line), layout.content_width))
        .collect::<Vec<_>>();
    labeled_rows(label, content, &layout, limit, cut, error, more_target)
}

/// The most of a detail that can possibly reach the screen, cut *before*
/// it is wrapped. A collapsed row keeps four to eight lines; wrapping
/// all 16 KiB of a tool payload to throw away 99% of the result is the
/// single most expensive thing such a row did.
///
/// A wrapped row is never longer than the content column, so `limit`
/// source lines of `limit × width` characters can always fill `limit`
/// rows; one extra line is taken so a block that just fits is not
/// reported as truncated. The flag says whether anything was left out.
fn detail_source_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
    limit: usize,
    content_width: usize,
) -> (Vec<String>, bool) {
    let mut lines = lines;
    let mut source: Vec<String> = lines
        .by_ref()
        .take(limit.saturating_add(1))
        .map(safe_text)
        .collect();
    let mut cut = lines.next().is_some();
    let line_chars = limit.saturating_mul(content_width).saturating_add(1);
    for line in &mut source {
        if line.chars().count() > line_chars {
            *line = line.chars().take(line_chars).collect();
            cut = true;
        }
    }
    if source.is_empty() {
        source.push(String::new());
    }
    (source, cut)
}

/// What the block of `±` lines is: a write that replaced an existing
/// file paints its whole body `+`, which reads as a new file — the
/// label is what says otherwise. The tool's own result is the only
/// thing that knows (the arguments carry no previous content).
fn diff_label(name: &str, result: Option<&str>) -> &'static str {
    if name == "write" && result.is_some_and(|text| text.starts_with("overwrote")) {
        "rewrite"
    } else {
        "diff"
    }
}

fn tool_diff_rows(
    diff: &[diff::DiffLine],
    label: &str,
    width: u16,
    indent: usize,
    limit: usize,
    more_target: Option<TranscriptHitTarget>,
) -> Vec<TranscriptRow> {
    let width = width as usize;
    if width == 0 {
        return vec![TranscriptRow {
            line: Line::default(),
            target: None,
        }];
    }
    let layout = detail_layout(width, indent);
    // Same bargain as `tool_detail_rows`: a diff of a large edit is
    // hundreds of lines and a collapsed row shows eight of them.
    let shown = diff.len().min(limit.saturating_add(1));
    let cut = diff.len() > shown;
    let content = diff[..shown]
        .iter()
        .flat_map(|line| {
            let (marker, color, background) = match line.kind {
                diff::DiffKind::Added => ("+", theme::SUCCESS, Some(theme::DIFF_ADD_BG)),
                diff::DiffKind::Removed => ("-", ERROR, Some(theme::DIFF_DEL_BG)),
                diff::DiffKind::Context => (" ", MUTED, None),
            };
            let mut style = Style::default().fg(color);
            if let Some(background) = background {
                style = style.bg(background);
            }
            wrap_styled_line(
                Line::from(Span::styled(
                    format!("{marker} {}", safe_text(&line.text)),
                    style,
                )),
                layout.content_width,
            )
            .into_iter()
            .map(|line| pad_background(line, layout.content_width, background))
            .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    labeled_rows(label, content, &layout, limit, cut, false, more_target)
}

/// A reply's markdown, labelled and wrapped. `continued` says rows
/// were already drawn for the text before this one, so the label goes
/// on none of these and a leading blank line still separates.
fn assistant_lines(text: &str, width: u16, continued: bool) -> Vec<Line<'static>> {
    let mut output = Vec::new();
    let mut first = !continued;
    let label_width = 5usize.min(width.saturating_sub(2) as usize);
    let content_width = (width as usize).saturating_sub(label_width);
    let rendered = if continued {
        markdown::render_continuation(text, content_width)
    } else {
        markdown::render(text, content_width)
    };
    for line in rendered {
        if line.spans.is_empty() {
            output.push(Line::default());
            continue;
        }
        for mut line in wrap_markdown_line(line, content_width) {
            for span in &mut line.spans {
                if span.style.fg.is_none() {
                    span.style = span.style.fg(theme::PRIMARY);
                }
            }
            let label = if first {
                truncate_display("ilar ", label_width, Truncation::Right)
            } else {
                " ".repeat(label_width)
            };
            first = false;
            let mut spans = vec![Span::styled(label, theme::title(theme::ASSISTANT))];
            spans.append(&mut line.spans);
            output.push(Line::from(spans));
        }
    }
    output
}

pub(crate) fn transcript_entry_lines(
    entry: &Line_,
    width: u16,
    now: std::time::Instant,
    activity_started: std::time::Instant,
) -> Vec<Line<'static>> {
    match entry {
        Line_::Assistant { text, at } => reply_rows(text, *at, width, &mut None)
            .into_vec()
            .into_iter()
            .map(|row| row.line)
            .collect(),
        Line_::Thought {
            id,
            text,
            complete,
            expanded,
        } => {
            // Lowercase, like every other row label: `you`, `task`,
            // `tool`. This one shouted for no reason anyone could name.
            let state = if *complete { "thought" } else { "thinking" };
            // Reasoning summaries lead with their headline (bold/heading);
            // raw streamed thinking is most useful tail-first — show the
            // line currently being written. Completed thoughts show their
            // lead either way.
            let summary_style = {
                let trimmed = text.trim_start();
                trimmed.starts_with("**") || trimmed.starts_with('#')
            };
            let title = if *complete || summary_style {
                reasoning_summary_title(text)
            } else {
                text.lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| line.to_string())
                    .unwrap_or_else(|| reasoning_summary_title(text))
            };
            // ▸/▾ is a promise that a click does something. A row with
            // no id has no click target — the nested previews under an
            // agent are like this, and half of them have no body to show
            // either — so it gets a bullet, not a disclosure that lies.
            let disclosure = match (id.is_empty(), expanded) {
                (true, _) => "·",
                (false, true) => "▾",
                (false, false) => "▸",
            };
            // The label carries the hue and the title carries the text:
            // these rows repeat more than any other, and a full line of
            // saturated colour on each one flattens the whole transcript.
            let label = format!("{disclosure} {state}: ");
            let title = truncate_display(
                &title,
                (width as usize).saturating_sub(label.chars().count()),
                Truncation::Right,
            );
            let mut output = vec![Line::from(vec![
                Span::styled(label, Style::default().fg(theme::REASONING)),
                Span::styled(title, Style::default().fg(theme::SECONDARY)),
            ])];
            if *expanded {
                for line in safe_lines(text) {
                    output.push(Line::from(vec![
                        Span::styled("  │ ", Style::default().fg(theme::REASONING)),
                        Span::styled(line, Style::default().fg(MUTED)),
                    ]));
                }
            }
            output
        }
        Line_::User { text, at } => {
            let (body, stamp) = stamp_layout(*at, width);
            stamped_rows(
                speaker_lines(text, "you  ", theme::USER),
                body,
                stamp.as_deref(),
            )
        }
        // The same shape, a different speaker: this one came from the
        // agent that delegated the work.
        Line_::Incoming(text) => speaker_lines(text, "from ", theme::REASONING),
        Line_::Task { text, expanded, .. } => {
            notification_lines(text, *expanded, "task ", theme::REASONING, width)
        }
        Line_::Job { text, expanded, .. } => {
            notification_lines(text, *expanded, "job  ", theme::WAITING, width)
        }
        Line_::Note { text, expanded, .. } => {
            notification_lines(text, *expanded, "past ", theme::MUTED, width)
        }
        // Production tool rendering goes through `tool_entry_rows`,
        // which owns disclosure, grouping and child timelines;
        // `transcript_entry_rows` routes every tool line there before
        // this function is reached. The flat single-row form survives
        // for exhaustiveness and for the tests that render one row in
        // isolation.
        Line_::Tool {
            name,
            kind,
            arguments,
            state,
            progress,
            ..
        } => vec![tool_line_with_disclosure(
            name,
            kind,
            arguments,
            *state,
            width,
            now.saturating_duration_since(activity_started),
            *progress,
            now,
            false,
            false,
            0,
        )],
        Line_::System(text) => {
            // A turn-killing error is not the same kind of line as
            // "switched to …": the gutter says so, the words stay
            // readable where muted grey would bury them.
            let error = text.starts_with("error:") || text.starts_with("turn error:");
            let (gutter, body) = if error {
                (theme::ERROR, theme::PRIMARY)
            } else {
                (theme::MUTED, theme::MUTED)
            };
            safe_lines(text)
                .into_iter()
                .enumerate()
                .map(|(index, text)| {
                    Line::from(vec![
                        Span::styled(
                            if index == 0 { "—    " } else { "     " },
                            Style::default().fg(gutter),
                        ),
                        Span::styled(text, Style::default().fg(body)),
                    ])
                })
                .collect()
        }
    }
}

/// Render the transcript to shareable Markdown (palette: Export).
pub(crate) fn transcript_markdown(session_id: &str, lines: &[Line_]) -> String {
    let mut output = format!("# ilar session {session_id}\n");
    append_markdown(&mut output, lines);
    output
}

/// The rows as Markdown, recursing into an agent row's child timeline
/// so a delegation exports with the work it did, not just its name.
fn append_markdown(output: &mut String, lines: &[Line_]) {
    for line in lines {
        match line {
            Line_::User { text, .. } => {
                output.push_str("\n## You\n\n");
                output.push_str(text);
                output.push('\n');
            }
            Line_::Incoming(text) => {
                output.push_str("\n## From the parent\n\n");
                output.push_str(text);
                output.push('\n');
            }
            Line_::Assistant { text, .. } => {
                output.push_str("\n## ilar\n\n");
                output.push_str(text);
                output.push('\n');
            }
            Line_::Thought { text, .. } => {
                output.push_str("\n**Thought:**\n\n");
                for line in text.lines() {
                    output.push_str("> ");
                    output.push_str(line);
                    output.push('\n');
                }
            }
            Line_::Tool {
                name,
                arguments,
                result,
                state,
                ..
            } => {
                let outcome = match state {
                    ToolState::Failed => " (failed)",
                    _ => "",
                };
                output.push_str(&format!("\n- `{name}` {arguments}{outcome}\n"));
                if let Some(result) = result {
                    output.push_str("\n```\n");
                    for line in result.lines().take(40) {
                        output.push_str(line);
                        output.push('\n');
                    }
                    if result.lines().count() > 40 {
                        output.push_str("… (truncated)\n");
                    }
                    output.push_str("```\n");
                }
            }
            Line_::Task { text, .. }
            | Line_::Job { text, .. }
            | Line_::Note { text, .. }
            | Line_::System(text) => {
                let mut rows = text.lines();
                output.push_str(&format!("\n*{}*\n", rows.next().unwrap_or("")));
                // The body — a task's result, the compaction summary —
                // is the part worth sharing; a headline alone says only
                // that something happened.
                let body: Vec<&str> = rows.collect();
                if !body.is_empty() {
                    output.push('\n');
                    for row in body {
                        output.push_str("> ");
                        output.push_str(row);
                        output.push('\n');
                    }
                }
            }
        }
        if let Line_::Tool {
            name, child_lines, ..
        } = line
            && !child_lines.is_empty()
        {
            output.push_str(&format!("\n<details><summary>{name} timeline</summary>\n"));
            append_markdown(output, child_lines);
            output.push_str("\n</details>\n");
        }
    }
}

/// Live thinking is kept as a bounded tail: enough to inspect what the
/// model is doing without letting 100KB+ reasoning bloat the transcript.
const MAX_THOUGHT_CHARS: usize = 64 * 1024;

fn append_thought_tail(text: &mut String, delta: &str) {
    text.push_str(delta);
    if text.len() > MAX_THOUGHT_CHARS {
        *text = format!("…{}", ilar::text::tail_str(text, MAX_THOUGHT_CHARS));
    }
}

/// The name a row shows: the tool's own, or `agent@model` when the
/// task carries an explicit model override.
fn display_name(tool_name: &str, kind: &ToolKind) -> String {
    match kind {
        ToolKind::Tool => tool_name.to_string(),
        ToolKind::Agent { name, model } => match model {
            Some(model) => format!("{name}@{}", model.split('/').next_back().unwrap_or(model)),
            None => name.clone(),
        },
    }
}

/// One tool row with no disclosure state — a test seam. Nothing in the
/// running TUI renders a tool line this way: `tool_entry_rows` owns the
/// real path, expansion and all.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn tool_line(
    name: &str,
    kind: &ToolKind,
    arguments: &str,
    state: ToolState,
    width: u16,
    elapsed: std::time::Duration,
    progress: ToolProgress,
    now: std::time::Instant,
) -> Line<'static> {
    tool_line_with_disclosure(
        name, kind, arguments, state, width, elapsed, progress, now, false, false, 0,
    )
}

#[allow(clippy::too_many_arguments)]
fn tool_line_with_disclosure(
    name: &str,
    kind: &ToolKind,
    arguments: &str,
    state: ToolState,
    width: u16,
    elapsed: std::time::Duration,
    progress: ToolProgress,
    now: std::time::Instant,
    expanded: bool,
    full: bool,
    name_column: usize,
) -> Line<'static> {
    let width = width as usize;
    let tool_name = name;
    let arguments = safe_text(arguments)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name = display_name(tool_name, kind);
    let (label, label_color) = match kind {
        ToolKind::Tool => ("tool", theme::SECONDARY),
        // `task` for the what, `agent` for the who: the row's name
        // column already says which agent (`explore@flash`), and the
        // result row it pairs with is `task ▸`.
        ToolKind::Agent { .. } => ("task", theme::REASONING),
    };
    let label = if width >= 72 {
        format!("{label:<6}")
    } else {
        format!("{label} ")
    };
    let (state_icon, state_color) = match state {
        ToolState::Running => {
            let frames = ["◐", "◓", "◑", "◒"];
            (
                frames[(elapsed.as_millis() / 160) as usize % frames.len()],
                TOOL_ACTIVE,
            )
        }
        ToolState::Complete => ("•", theme::SECONDARY),
        ToolState::Succeeded => ("✓", theme::SUCCESS),
        ToolState::Failed => ("×", ERROR),
    };
    // The same pair every other disclosure uses. There used to be a
    // third triangle for "expanded, and showing the whole result",
    // indistinguishable at a glance from the second; the state is a
    // word now, further down the row where truncation takes it first.
    let disclosure = if expanded { "▾" } else { "▸" };
    let fixed = UnicodeWidthStr::width(format!("{label}{disclosure}  ").as_str())
        + UnicodeWidthStr::width(state_icon);
    if width <= fixed {
        return Line::from(Span::styled(
            truncate_display(
                &format!("{label}{disclosure} {name} {state_icon}"),
                width,
                Truncation::Right,
            ),
            Style::default().fg(label_color),
        ));
    }
    let progress = match (state, progress) {
        (
            ToolState::Running,
            ToolProgress::Receiving {
                received_bytes,
                last_data,
            },
        ) => {
            let quiet = now.saturating_duration_since(last_data);
            if quiet >= std::time::Duration::from_secs(2) {
                format!(
                    "waiting for provider · {} received · last data {}s ago",
                    format_bytes(received_bytes),
                    quiet.as_secs()
                )
            } else {
                format!("receiving {}", format_bytes(received_bytes))
            }
        }
        (ToolState::Running, ToolProgress::Queued) => "queued".into(),
        (
            ToolState::Running,
            ToolProgress::Executing {
                received_bytes,
                started,
            },
        ) => {
            let elapsed = format_elapsed(now.saturating_duration_since(started));
            if tool_name == "task" {
                format!("running · {elapsed}")
            } else if tool_name == "write" && received_bytes > 0 {
                format!("writing {} · {elapsed}", format_bytes(received_bytes))
            } else if tool_name == "write" {
                format!("writing · {elapsed}")
            } else {
                format!("executing · {elapsed}")
            }
        }
        (ToolState::Complete, _) => "done".into(),
        _ => String::new(),
    };
    let progress_reserve = progress
        .split_whitespace()
        .next()
        .map(|label| UnicodeWidthStr::width(label) + 2)
        .unwrap_or(0);
    let available_name = width.saturating_sub(fixed).saturating_sub(progress_reserve);
    // A tool name is a word; an agent's carries its model override —
    // `explore@glm-4.7` — and a flat cap of 20 cut exactly the part
    // that says this one is not running on the default.
    let name_cap = match kind {
        ToolKind::Tool => 20,
        ToolKind::Agent { .. } => 32,
    };
    let name_limit = available_name.clamp(1, name_cap);
    let name = truncate_display(&name, name_limit, Truncation::Right);
    // Padded exactly to the widest sibling in the row's own group —
    // that is what alignment costs, and no more. A standalone row has
    // no siblings and no padding.
    let name_padding = if width >= 72 {
        name_column
            .min(name_limit)
            .saturating_sub(UnicodeWidthStr::width(name.as_str()))
    } else {
        0
    };
    let used = fixed + UnicodeWidthStr::width(name.as_str()) + name_padding;
    let details_color = if progress.starts_with("waiting") || progress == "queued" {
        theme::WAITING
    } else {
        theme::SECONDARY
    };
    // What the call is about first, its state behind — and the state
    // keeps its room rather than giving way. The two used to be one
    // string cut from the right, so on a narrow row whichever came
    // second vanished whole: `executing · 3s · cargo t…` said the
    // state twice, once in the spinner, and never named the command.
    let room = width.saturating_sub(used).saturating_sub(1);
    let details = match (arguments.is_empty(), progress.is_empty()) {
        (false, false) => {
            let reserved = UnicodeWidthStr::width(progress.as_str()) + 3;
            match room.checked_sub(reserved).filter(|room| *room >= 4) {
                Some(for_arguments) => format!(
                    "{} · {progress}",
                    truncate_display(&arguments, for_arguments, Truncation::Right)
                ),
                // Not enough for both: the state, which is short and
                // whole. A row this narrow cannot say anything useful
                // about the command either way.
                None => progress,
            }
        }
        (false, true) => arguments,
        (true, false) => progress,
        (true, true) => String::new(),
    };
    // The third disclosure state, in a word rather than in a third
    // triangle nobody could tell from the second. It rides at the end
    // of the details, where truncation takes it before it takes what
    // the call was about.
    let details = match (expanded && full, details.is_empty()) {
        (true, true) => "full".to_string(),
        (true, false) => format!("{details} · full"),
        (false, _) => details,
    };
    let details = truncate_display(&details, room, Truncation::Right);
    let mut spans = vec![
        Span::styled(label, Style::default().fg(label_color)),
        Span::styled(
            format!("{disclosure} "),
            Style::default().fg(theme::SECONDARY),
        ),
        Span::styled(
            format!("{name}{}", " ".repeat(name_padding)),
            Style::default()
                .fg(theme::PRIMARY)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {state_icon}"), Style::default().fg(state_color)),
    ];
    if !details.is_empty() {
        spans.push(Span::styled(
            format!(" {details}"),
            Style::default().fg(details_color),
        ));
    }
    Line::from(spans)
}
/// Background-task/job notifications render like subagent rows: a
/// one-line headline with a disclosure, the body only when expanded.
fn notification_lines(
    text: &str,
    expanded: bool,
    label: &str,
    color: ratatui::style::Color,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = safe_lines(text).into_iter();
    let headline = lines.next().unwrap_or_default();
    let body: Vec<String> = lines.collect();
    let disclosure = if body.is_empty() {
        "  "
    } else if expanded {
        "▾ "
    } else {
        "▸ "
    };
    let mut output = vec![Line::from(vec![
        Span::styled(label.to_string(), theme::title(color)),
        Span::styled(disclosure.to_string(), Style::default().fg(color)),
        Span::styled(
            truncate_display(
                &headline,
                (width as usize).saturating_sub(label.len() + 2),
                Truncation::Right,
            ),
            Style::default().fg(theme::PRIMARY),
        ),
    ])];
    if expanded {
        for line in body {
            output.push(Line::from(vec![
                Span::raw("     ".to_string()),
                Span::styled(line, Style::default().fg(MUTED)),
            ]));
        }
    } else if !body.is_empty() {
        output.push(Line::from(vec![
            Span::raw("     ".to_string()),
            Span::styled(
                {
                    // "line(s)" made the reader do the grammar; and
                    // Enter on a targeted row expands it too, which
                    // "click to expand" said was the only way.
                    let more = if body.len() == 1 {
                        "1 more line".to_string()
                    } else {
                        format!("{} more lines", body.len())
                    };
                    format!("… {more} — click or Enter to expand")
                },
                Style::default().fg(MUTED),
            ),
        ]));
    }
    output
}

/// The row a finished turn leaves: how long it worked, how it ended
/// and when, and what it left running. Scrolling back, it is what says
/// when each thing happened; a turn from another day says which.
pub(crate) fn turn_footer(
    worked: std::time::Duration,
    ending: &str,
    at: chrono::DateTime<chrono::Local>,
    now: chrono::DateTime<chrono::Local>,
    background: usize,
) -> String {
    let when = if at.date_naive() == now.date_naive() {
        at.format("%H:%M")
    } else {
        at.format("%b %-d %H:%M")
    };
    let mut footer = format!("worked {} · {ending} {when}", format_elapsed(worked));
    if background > 0 {
        footer.push_str(&format!(
            " · {} still running",
            ilar::text::plural(background, "background task")
        ));
    }
    footer
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_turn_footer_says_how_long_how_it_ended_when_and_what_still_runs() {
        use chrono::TimeZone as _;
        let at = chrono::Local
            .with_ymd_and_hms(2026, 9, 23, 13, 51, 20)
            .unwrap();
        let long = std::time::Duration::from_secs(217);
        assert_eq!(
            super::turn_footer(long, "done", at, at, 0),
            "worked 3m 37s · done 13:51"
        );
        assert_eq!(
            super::turn_footer(long, "aborted", at, at, 1),
            "worked 3m 37s · aborted 13:51 · 1 background task still running"
        );
        let next_week = at + chrono::Duration::days(7);
        assert_eq!(
            super::turn_footer(std::time::Duration::from_secs(4), "done", at, next_week, 2),
            "worked 4s · done Sep 23 13:51 · 2 background tasks still running"
        );
    }

    /// A wrapped row keeps its gutter: continuation rows sit under the
    /// label, not at column 0, and none of them overflows.
    /// A row is cut from the right, so whichever of the command and
    /// the state came second used to vanish whole. The command leads
    /// and the state keeps its room; only when neither fits does the
    /// state win, being short and the only thing a row that narrow can
    /// carry.
    #[test]
    fn a_running_row_names_its_command_and_keeps_its_state() {
        let now = std::time::Instant::now();
        let row = |width: u16| {
            rendered_text(&tool_line(
                "bash",
                &ToolKind::Tool,
                "git status --short && find . -maxdepth 3 -type f | sort",
                ToolState::Running,
                width,
                std::time::Duration::ZERO,
                ToolProgress::Queued,
                now,
            ))
        };

        // Wide: both, command first.
        let wide = row(100);
        assert!(wide.contains("git status"), "{wide}");
        assert!(wide.ends_with("queued"), "{wide}");
        // Narrow: the state, whole rather than cut to `queue…`.
        let narrow = row(30);
        assert!(narrow.contains("queued"), "{narrow}");
    }

    /// An agent's name carries its model override, and a flat cap of
    /// twenty cut exactly the part that says this one is not on the
    /// default.
    #[test]
    fn an_agent_name_keeps_the_model_it_was_pinned_to() {
        let now = std::time::Instant::now();
        let pinned = rendered_text(&tool_line(
            "task",
            &ToolKind::Agent {
                name: "repository-reviewer".into(),
                model: Some("zai/glm-5.3".into()),
            },
            "inspect every lifecycle path",
            ToolState::Running,
            120,
            std::time::Duration::ZERO,
            ToolProgress::None,
            now,
        ));
        assert!(pinned.contains("repository-reviewer@glm-5.3"), "{pinned}");
    }

    /// Three tool states, two triangles: the third one said `▼` where
    /// the second says `▾`, which nobody could tell apart at a glance.
    /// The state is a word now, at the end of the details where
    /// truncation takes it before it takes the call.
    #[test]
    fn the_third_disclosure_state_is_a_word_not_a_third_triangle() {
        let now = std::time::Instant::now();
        let row = |expanded, full| {
            rendered_text(&tool_line_with_disclosure(
                "read",
                &ToolKind::Tool,
                "src/main.rs",
                ToolState::Succeeded,
                100,
                std::time::Duration::ZERO,
                ToolProgress::None,
                now,
                expanded,
                full,
                0,
            ))
        };

        assert!(row(false, false).contains('▸'), "{}", row(false, false));
        assert!(row(true, false).contains('▾'), "{}", row(true, false));
        // Expanded and showing the whole result: the same triangle as
        // any other expanded row, and a word for what is different.
        let whole = row(true, true);
        assert!(whole.contains('▾'), "{whole}");
        assert!(whole.contains("full"), "{whole}");
        assert!(!whole.contains('▼'), "{whole}");
        // And the word is not there when it would be a lie.
        assert!(!row(true, false).contains("full"));
        assert!(!row(false, true).contains("full"));
    }

    #[test]
    fn wrapped_rows_keep_their_gutter() {
        let now = std::time::Instant::now();
        let text = |line: &ratatui::text::Line<'_>| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        let long = "the quick brown fox jumps over the lazy dog and keeps going well past the edge";
        for entry in [
            Line_::user(long.into()),
            Line_::System(long.into()),
            Line_::Task {
                id: "t".into(),
                text: format!("{long}\nbody line that is also rather long and wraps around too"),
                expanded: true,
            },
        ] {
            let rows: Vec<_> = transcript_entry_lines(&entry, 30, now, now)
                .into_iter()
                .flat_map(|line| wrap_entry_line(line, 30))
                .collect();
            assert!(
                rows.len() > 2,
                "{:?}",
                rows.iter().map(text).collect::<Vec<_>>()
            );
            for (index, row) in rows.iter().enumerate() {
                let rendered = text(row);
                assert!(row.width() <= 30, "{rendered:?}");
                if index > 0 {
                    assert!(
                        rendered.starts_with("     "),
                        "row {index} lost its gutter: {rendered:?}"
                    );
                }
            }
        }
        // A row that fits is untouched, gutter and all.
        let short = transcript_entry_lines(&Line_::user("hi".into()), 30, now, now);
        assert_eq!(wrap_entry_line(short[0].clone(), 30).len(), 1);
    }

    fn today_at(hour: u32, minute: u32, second: u32) -> Stamp {
        chrono::Local::now()
            .date_naive()
            .and_hms_opt(hour, minute, second)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap()
    }

    /// A message says when it came, at the right of its first row, and
    /// the body wraps short of it; without a time nothing moves.
    #[test]
    fn a_message_shows_its_time_on_its_first_row() {
        let now = std::time::Instant::now();
        let text = |line: &ratatui::text::Line<'_>| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        let long = "the quick brown fox jumps over the lazy dog and keeps going well past the edge";
        let at = Some(today_at(10, 9, 41));
        for (stamped, plain) in [
            (
                Line_::User {
                    text: long.into(),
                    at,
                },
                Line_::user(long.into()),
            ),
            (
                Line_::Assistant {
                    text: long.into(),
                    at,
                },
                Line_::assistant(long.into()),
            ),
        ] {
            let rows = transcript_entry_lines(&stamped, 60, now, now);
            let first = text(&rows[0]);
            assert!(first.ends_with(" 10:09:41"), "{first:?}");
            for row in &rows {
                assert!(row.width() <= 60, "{:?}", text(row));
            }
            assert!(rows[1..].iter().all(|row| !text(row).contains("10:09")));

            let unstamped = transcript_entry_lines(&plain, 60, now, now);
            assert!(unstamped.iter().all(|row| !text(row).contains("10:09")));
            assert!(unstamped.len() <= rows.len());
        }
        // Too narrow for both: the words keep the room.
        let narrow = transcript_entry_lines(
            &Line_::User {
                text: long.into(),
                at,
            },
            30,
            now,
            now,
        );
        assert!(narrow.iter().all(|row| !text(row).contains("10:09")));
    }

    #[test]
    fn a_message_from_another_day_says_which() {
        let now = today_at(12, 0, 0);
        assert_eq!(stamp_text(today_at(10, 9, 41), now), "10:09:41");
        let earlier = today_at(10, 9, 41) - chrono::Duration::days(1);
        assert_eq!(
            stamp_text(earlier, now),
            earlier.format("%b %-d 10:09:41").to_string()
        );
    }

    /// An error line is told apart from chatter by its gutter.
    #[test]
    fn an_error_line_paints_its_gutter() {
        let now = std::time::Instant::now();
        let error = transcript_entry_lines(&Line_::System("error: boom".into()), 80, now, now);
        assert_eq!(error[0].spans[0].style.fg, Some(theme::ERROR));
        let chatter = transcript_entry_lines(&Line_::System("switched to x".into()), 80, now, now);
        assert_eq!(chatter[0].spans[0].style.fg, Some(theme::MUTED));
    }

    use super::*;
    use crate::text::tests::rendered_text;

    #[test]
    fn truncated_detail_rows_and_collapsed_thought_previews_take_clicks() {
        let now = std::time::Instant::now();
        let tool = Line_::Tool {
            id: "call-1".into(),
            group_id: "g".into(),
            name: "read".into(),
            kind: ToolKind::Tool,
            arguments: "x".into(),
            argument_detail: "{}".into(),
            diff: Vec::new(),
            tail: String::new(),
            result: Some(
                (0..40)
                    .map(|index| format!("line {index}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            state: ToolState::Succeeded,
            progress: ToolProgress::None,
            expanded: true,
            full: false,
            child_lines: Vec::new(),
            child_group: 0,
            child_running: false,
            child_session_id: None,
        };
        let mut expanded_groups = std::collections::HashSet::new();
        expanded_groups.insert("g:call-1".to_string());
        let entries = transcript_entries(std::slice::from_ref(&tool), &expanded_groups);
        let rows = transcript_entry_rows(&entries[0], &expanded_groups, 100, now, now, false);
        let more_row = rows
            .iter()
            .find(|row| rendered_text(&row.line).contains("… more"))
            .expect("a truncated result row");
        assert_eq!(
            more_row.target,
            Some(TranscriptHitTarget::Tool("call-1".into())),
            "clicking the more row must advance the expansion"
        );

        // A collapsed notification row: the headline and its "… N more
        // line(s) — click to expand" hint both take the click.
        let text = (0..8)
            .map(|index| format!("body {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let task = Line_::Task {
            id: "t1".into(),
            text: text.clone(),
            expanded: false,
        };
        let entries = transcript_entries(std::slice::from_ref(&task), &expanded_groups);
        let rows = transcript_entry_rows(&entries[0], &expanded_groups, 100, now, now, false);
        assert!(rows.len() > 1);
        assert!(
            rows.iter()
                .any(|row| rendered_text(&row.line).contains("click or Enter to expand"))
        );
        assert!(
            rows.iter()
                .all(|row| row.target == Some(TranscriptHitTarget::Thought("t1".into()))),
            "every collapsed-preview row is a click target"
        );

        // Expanded, only the header keeps it: a stray click on a wall
        // of text must not collapse it.
        let task = Line_::Task {
            id: "t1".into(),
            text,
            expanded: true,
        };
        let entries = transcript_entries(std::slice::from_ref(&task), &expanded_groups);
        let rows = transcript_entry_rows(&entries[0], &expanded_groups, 100, now, now, false);
        assert_eq!(
            rows[0].target,
            Some(TranscriptHitTarget::Thought("t1".into()))
        );
        assert!(rows[1..].iter().all(|row| row.target.is_none()));
    }

    /// A one-line Task/Job draws no disclosure glyph (there is no body
    /// behind the headline), so it must not take a click target either:
    /// it would underline on hover and toggle nothing.
    #[test]
    fn a_single_line_notification_row_advertises_no_click() {
        let now = std::time::Instant::now();
        let expanded_groups = std::collections::HashSet::new();
        for line in [
            Line_::Task {
                id: "t1".into(),
                text: "task abc finished".into(),
                expanded: false,
            },
            Line_::Job {
                id: "j1".into(),
                text: "job done".into(),
                expanded: false,
            },
        ] {
            let entries = transcript_entries(std::slice::from_ref(&line), &expanded_groups);
            let rows = transcript_entry_rows(&entries[0], &expanded_groups, 100, now, now, false);
            assert!(
                rows.iter().all(|row| row.target.is_none()),
                "nothing to expand, nothing to click"
            );
        }
    }

    /// `write` diffs like `edit` does — same `diff` field, so the
    /// expanded row takes the shared `tool_diff_rows` path instead of
    /// the escaped-JSON argument detail.
    #[test]
    fn a_completed_write_call_carries_a_diff() {
        let mut lines = Vec::new();
        push_tool_row(&mut lines, "w1", "g".into(), "write");
        let arguments = serde_json::json!({"path": "f.rs", "content": "a\nb"}).to_string();
        complete_tool_input(&mut lines, "w1", &arguments);
        let Line_::Tool { diff, .. } = &lines[0] else {
            panic!("tool row")
        };
        assert_eq!(diff.len(), 2);
        assert!(diff.iter().all(|line| line.kind == diff::DiffKind::Added));
    }

    /// A tool row with an id, running, with `child_lines` of its own.
    fn agent_row(id: &str, child_lines: Vec<Line_>, expanded: bool) -> Line_ {
        Line_::Tool {
            id: id.into(),
            group_id: "g".into(),
            name: "task".into(),
            kind: ToolKind::Agent {
                name: "explore".into(),
                model: None,
            },
            arguments: "look around".into(),
            argument_detail: String::new(),
            diff: Vec::new(),
            tail: String::new(),
            result: None,
            state: ToolState::Running,
            progress: ToolProgress::None,
            expanded,
            full: false,
            child_lines,
            child_group: 0,
            child_running: true,
            child_session_id: None,
        }
    }

    /// A finished delegation keeps a digest, not a transcript: head,
    /// marker, tail. The child's log has the rest, one click away in
    /// the focus view.
    #[test]
    fn a_finished_child_squashes_to_a_bounded_digest() {
        let mut lines: Vec<Line_> = (0..100)
            .map(|i| Line_::System(format!("line {i}")))
            .collect();
        squash_finished_child(&mut lines);

        assert_eq!(lines.len(), SQUASHED_CHILD_HEAD + 1 + SQUASHED_CHILD_TAIL);
        assert!(matches!(&lines[0], Line_::System(text) if text == "line 0"));
        assert!(
            matches!(&lines[SQUASHED_CHILD_HEAD], Line_::System(text) if text.contains("68 lines folded")),
            "the marker names what it replaced"
        );
        assert!(matches!(lines.last(), Some(Line_::System(text)) if text == "line 99"));

        // Idempotent: the next TurnDone of a resumed child squashes
        // again without eating the digest.
        let digest = lines.clone();
        squash_finished_child(&mut lines);
        assert_eq!(lines, digest);

        // Short timelines are kept whole — a marker that replaces one
        // line pads instead of shrinking.
        let mut short: Vec<Line_> = (0..SQUASHED_CHILD_HEAD + SQUASHED_CHILD_TAIL)
            .map(|i| Line_::System(format!("s{i}")))
            .collect();
        let kept = short.clone();
        squash_finished_child(&mut short);
        assert_eq!(short, kept);
    }

    /// A background grandchild's row is where its future events
    /// attach — the lookup is by call id within this Vec — so the
    /// fold goes around live anchors, never through them. Cutting one
    /// would strand its events in the retry queue forever.
    #[test]
    fn a_squash_folds_around_live_anchor_rows() {
        let mut lines: Vec<Line_> = (0..40)
            .map(|i| Line_::System(format!("line {i}")))
            .collect();
        // A running grandchild anchor deep in the would-be cut.
        lines.insert(
            12,
            agent_row("grandchild", vec![Line_::System("working".into())], false),
        );
        squash_finished_child(&mut lines);

        assert!(
            lines
                .iter()
                .any(|line| matches!(line, Line_::Tool { id, .. } if id == "grandchild")),
            "the live anchor survives the fold"
        );
        assert!(
            lines.len() <= SQUASHED_CHILD_HEAD + 2 + SQUASHED_CHILD_TAIL,
            "the digest stays bounded around it"
        );
    }

    /// Compaction keeps the rows and sheds what they carry: the model
    /// no longer remembers these payloads, so RAM stops holding them.
    #[test]
    fn shedding_strips_payloads_but_keeps_the_rows() {
        let child: Vec<Line_> = (0..100).map(|i| Line_::System(format!("c{i}"))).collect();
        let mut row = agent_row("a", child, false);
        let Line_::Tool {
            argument_detail,
            tail,
            result,
            state,
            child_running,
            ..
        } = &mut row
        else {
            unreachable!()
        };
        *argument_detail = "x".repeat(50_000);
        *tail = "y".repeat(50_000);
        *result = Some("z".repeat(50_000));
        *state = ToolState::Succeeded;
        *child_running = false;

        let mut lines = vec![Line_::assistant("kept prose".into()), row];
        shed_payloads(&mut lines);

        assert!(matches!(&lines[0], Line_::Assistant { text, .. } if text == "kept prose"));
        let Line_::Tool {
            argument_detail,
            tail,
            result,
            child_lines,
            ..
        } = &lines[1]
        else {
            panic!("the row itself must survive the shed");
        };
        assert!(argument_detail.is_empty());
        assert!(tail.is_empty());
        let kept = result.as_ref().unwrap();
        assert!(kept.chars().count() <= SHED_RESULT_CHARS + 40);
        assert!(kept.ends_with("[trimmed after compaction]"));
        assert!(child_lines.len() <= SQUASHED_CHILD_HEAD + 1 + SQUASHED_CHILD_TAIL);
    }

    /// A child still streaming is not shed: its timeline is live
    /// surface, and its own TurnDone squashes it.
    #[test]
    fn a_running_child_is_not_shed() {
        let child: Vec<Line_> = (0..100).map(|i| Line_::System(format!("c{i}"))).collect();
        let mut lines = vec![agent_row("a", child, true)];
        shed_payloads(&mut lines);
        let Line_::Tool { child_lines, .. } = &lines[0] else {
            unreachable!()
        };
        assert_eq!(child_lines.len(), 100);
    }

    /// An expanded agent row whose child is still running is `animated`,
    /// so the cache re-renders it at up to 20 fps — and it used to
    /// deep-clone and re-render the child's whole transcript each time,
    /// exactly while the user was watching the subagent work.
    #[test]
    fn an_animating_agent_row_does_not_re_render_its_child_transcript() {
        let child: Vec<Line_> = (0..60)
            .map(|index| Line_::assistant(format!("## step {index}\n\nbody *text* here")))
            .collect();
        let lines = vec![agent_row("task-1", child, true)];
        let groups = std::collections::HashSet::new();
        let start = std::time::Instant::now();
        let mut cache = TranscriptRenderCache::default();
        cache.update(&lines, &groups, 1, 80, start, start);
        let rows = cache.visible_rows(0, 40, &[]);
        assert_eq!(cache.child_renders(), 1);

        // Ten animation frames, no marks: the clock moved, the model
        // did not.
        for frame in 1..=10 {
            cache.update(
                &lines,
                &groups,
                1,
                80,
                start + std::time::Duration::from_millis(50 * frame),
                start,
            );
        }
        assert_eq!(
            cache.child_renders(),
            1,
            "the child timeline is rendered once, not once per frame"
        );
        let after = cache.visible_rows(0, 40, &[]);
        // The header keeps its spinner — that is what "animated" is
        // for — and everything below it is the child, unchanged.
        let child_text = |rows: &[TranscriptRow]| {
            rows.iter()
                .skip(1)
                .map(|row| rendered_text(&row.line))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            child_text(&rows),
            child_text(&after),
            "and it still shows the same rows"
        );
        assert_ne!(
            rendered_text(&rows[0].line),
            rendered_text(&after[0].line),
            "while the row's own spinner keeps turning"
        );

        // A change to the child marks the entry, and the rows follow it.
        let mut grown = lines.clone();
        if let Some(Line_::Tool { child_lines, .. }) = grown.first_mut() {
            child_lines.push(Line_::assistant("the last word".into()));
        }
        cache.mark_dirty_from(0, 2);
        cache.update(&grown, &groups, 2, 80, start, start);
        assert!(
            cache
                .visible_rows(0, 200, &[])
                .iter()
                .any(|row| rendered_text(&row.line).contains("the last word"))
        );
    }

    /// Not rendering the child again was half of it: the memo then
    /// handed its rows back by deep clone — every span's String of a
    /// subagent's whole transcript, per frame. The entry and the memo
    /// hold the same allocation now, and an animation frame moves a
    /// reference count.
    #[test]
    fn an_animating_agent_row_shares_its_child_rows_rather_than_copying_them() {
        let child: Vec<Line_> = (0..60)
            .map(|index| Line_::assistant(format!("step {index}")))
            .collect();
        let lines = vec![agent_row("task-1", child, true)];
        let groups = std::collections::HashSet::new();
        let start = std::time::Instant::now();
        let mut cache = TranscriptRenderCache::default();
        cache.update(&lines, &groups, 1, 80, start, start);
        for frame in 1..=3 {
            cache.update(
                &lines,
                &groups,
                1,
                80,
                start + std::time::Duration::from_millis(50 * frame),
                start,
            );
        }
        let entry = &cache.entries[0];
        let shared = entry.rows.shared_runs();
        assert_eq!(shared.len(), 1, "the child timeline is one shared run");
        let memo = entry
            .children
            .rows
            .get("task-1")
            .expect("the memo holds it");
        assert!(
            std::sync::Arc::ptr_eq(shared[0], memo),
            "and it is the memo's own allocation, not a copy of it"
        );
        assert_eq!(
            std::sync::Arc::strong_count(memo),
            2,
            "held twice: entry and memo"
        );
        // The rows still read as one sequence across the runs.
        assert_eq!(entry.rows.len(), entry.rows.iter().count());
        assert!(
            shared[0]
                .iter()
                .any(|row| rendered_text(&row.line).contains("step 0")),
            "and the shared run is the child's timeline"
        );
        assert!(entry.rows.get(entry.rows.len()).is_none());
    }

    /// Two live agent rows, one screen: only the one on it is rebuilt
    /// per frame. Scroll to the other and it is rebuilt on the next.
    #[test]
    fn an_animated_entry_off_screen_is_not_rebuilt_every_frame() {
        let child = |tag: &str| -> Vec<Line_> {
            (0..40)
                .map(|index| Line_::System(format!("{tag} {index}")))
                .collect()
        };
        let lines = vec![
            agent_row("task-1", child("first"), true),
            agent_row("task-2", child("second"), true),
        ];
        let groups = std::collections::HashSet::new();
        let start = std::time::Instant::now();
        let mut cache = TranscriptRenderCache::default();
        cache.update(&lines, &groups, 1, 80, start, start);
        let first_rows = cache.entries[0].rows.len();
        assert!(
            first_rows > 40,
            "an expanded agent row is taller than a screen"
        );
        cache.visible_rows(0, 10, &[]);
        let before = cache.rebuilds;
        let frame = |cache: &mut TranscriptRenderCache, n: u64| {
            cache.update(
                &lines,
                &groups,
                1,
                80,
                // Past the spinner's 160 ms step, so a re-render shows.
                start + std::time::Duration::from_millis(200 * n),
                start,
            );
        };
        frame(&mut cache, 1);
        assert_eq!(cache.rebuilds - before, 1, "only the row on screen");
        let stale = rendered_text(&cache.entries[1].rows.get(1).unwrap().line);

        // Scroll down to the second: it animates, the first does not.
        cache.visible_rows(first_rows + 2, 10, &[]);
        let before = cache.rebuilds;
        frame(&mut cache, 2);
        assert_eq!(cache.rebuilds - before, 1);
        let fresh = rendered_text(&cache.entries[1].rows.get(1).unwrap().line);
        assert_ne!(stale, fresh, "its spinner caught up");

        // Straddling both: both.
        cache.visible_rows(first_rows - 2, 10, &[]);
        let before = cache.rebuilds;
        frame(&mut cache, 3);
        assert_eq!(cache.rebuilds - before, 2);
    }

    /// The memo's whole claim: a reply rendered delta by delta through
    /// it is, row for row and span for span, the reply rendered whole.
    /// The corpus is every block kind the renderer knows, split at
    /// every awkward place a delta can land.
    #[test]
    fn a_reply_rendered_in_deltas_matches_one_rendered_whole() {
        let long = "a very long paragraph that wraps ".repeat(8)
            + "\n\nand another "
            + &"word ".repeat(40);
        let corpus: Vec<String> = [
            "plain paragraph only",
            "one\n\ntwo\n\nthree",
            "intro\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\nafter",
            "```\nunclosed fence\n\nstill code",
            "| a | b |\n|---|---|\n| 1 | 2 |\n\ntext\n\n| c |\n|---|\n| 3 |",
            "- one\n- two\n\n  continued\n\n1. x\n2. y",
            "# Heading\n\n> quote\n\n---\n\ntail",
            "\n\nleading blanks\n\n\n\nthree blanks\n\n",
            "tabs\there\n\n~~~\ncode with ``` inside\n~~~\n\nend",
            "**bold across\n\nparagraphs**",
            "line\r\nwith\r\n\r\ncrlf",
            "bell \u{7} here\n\n\u{7}```\nfenced after a control char\n\nblank inside\n```\n\nout",
            "````\n```\ninner fence\n\n```\n````\n\ndone",
            &long,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for (text, at) in corpus
            .iter()
            .flat_map(|text| [(text, None), (text, Some(today_at(10, 9, 41)))])
        {
            let width = 40;
            let whole = reply_rows(text, at, width, &mut None).into_vec();
            for step in [1usize, 3, 7, 50] {
                let mut memo = None;
                let mut rows = Vec::new();
                let mut end = 0;
                while end < text.len() {
                    end = (end + step).min(text.len());
                    while !text.is_char_boundary(end) {
                        end += 1;
                    }
                    rows = reply_rows(&text[..end], at, width, &mut memo).into_vec();
                }
                assert_eq!(rows.len(), whole.len(), "{text:?} in steps of {step}");
                for (index, (streamed, direct)) in rows.iter().zip(&whole).enumerate() {
                    assert_eq!(
                        streamed.line, direct.line,
                        "{text:?} in steps of {step}, row {index}"
                    );
                }
            }
        }
    }

    /// And it is a memo, not a re-render with extra steps: the settled
    /// rows are the same allocation from one delta to the next, and the
    /// prefix moves only when a new blank line settles a block.
    #[test]
    fn a_reply_memo_settles_at_the_last_blank_line_and_shares_its_rows() {
        let mut memo = None;
        reply_rows("one\n\ntwo\n\nthr", None, 40, &mut memo);
        let first = memo.as_ref().expect("settled");
        assert_eq!(first.prefix, "one\n\ntwo\n");
        let held = first
            .blocks
            .iter()
            .map(std::sync::Arc::clone)
            .collect::<Vec<_>>();

        reply_rows("one\n\ntwo\n\nthree", None, 40, &mut memo);
        let same = memo.as_ref().unwrap();
        assert_eq!(same.prefix, "one\n\ntwo\n");
        assert_eq!(same.blocks.len(), held.len());
        assert!(
            same.blocks
                .iter()
                .zip(&held)
                .all(|(a, b)| std::sync::Arc::ptr_eq(a, b)),
            "no block settled: nothing copied"
        );

        reply_rows("one\n\ntwo\n\nthree\n\nfour", None, 40, &mut memo);
        let grown = memo.as_ref().unwrap();
        assert_eq!(grown.prefix, "one\n\ntwo\n\nthree\n");
        // The settle is one new block; the earlier ones are untouched.
        assert!(std::sync::Arc::ptr_eq(&grown.blocks[0], &held[0]));
        assert_eq!(
            grown.blocks.iter().map(|block| block.len()).sum::<usize>(),
            5,
            "one, sep, two, sep, three"
        );

        // A text that does not extend the prefix starts over.
        reply_rows("something else\n\nentirely", None, 40, &mut memo);
        assert_eq!(memo.as_ref().unwrap().prefix, "something else\n");
        // No blank line yet: nothing to keep.
        reply_rows("still going", None, 40, &mut memo);
        assert!(memo.is_none());
    }

    /// The cache carries the memo across the rebuild a delta marks:
    /// the entry is torn down and built again at the same line, and its
    /// settled rows come with it.
    #[test]
    fn a_streaming_entry_keeps_its_settled_rows_across_rebuilds() {
        let groups = std::collections::HashSet::new();
        let now = std::time::Instant::now();
        let mut cache = TranscriptRenderCache::default();
        let mut lines = vec![Line_::user("go".into()), Line_::assistant("a\n\nb".into())];
        cache.update(&lines, &groups, 1, 80, now, now);
        assert_eq!(
            cache.entries[1]
                .children
                .reply
                .as_ref()
                .map(|m| m.prefix.as_str()),
            Some("a\n")
        );
        let at = append_text_delta(&mut lines, "\n\nc");
        cache.mark_dirty_from(at, 2);
        cache.update(&lines, &groups, 2, 80, now, now);
        let memo = cache.entries[1].children.reply.as_ref().expect("carried");
        assert_eq!(memo.prefix, "a\n\nb\n");
        // A reply that is no longer the last line is finished: its memo
        // goes, so a restored session does not hold every reply twice.
        lines.push(Line_::user("more".into()));
        cache.mark_dirty_from(2, 3);
        cache.update(&lines, &groups, 3, 80, now, now);
        assert!(
            cache.entries[1].children.reply.is_some(),
            "not rebuilt, still held"
        );
        cache.mark_dirty_from(1, 4);
        cache.update(&lines, &groups, 4, 80, now, now);
        assert!(
            cache.entries[1].children.reply.is_none(),
            "rebuilt behind another line: dropped"
        );
        let mut fresh = TranscriptRenderCache::default();
        fresh.update(&lines, &groups, 1, 80, now, now);
        let text = |cache: &TranscriptRenderCache| {
            cache
                .visible_rows(0, 50, &[])
                .iter()
                .map(|row| rendered_text(&row.line))
                .collect::<Vec<_>>()
        };
        assert_eq!(text(&cache), text(&fresh));
    }

    /// Runs are an implementation detail of the cache; read out flat,
    /// they are the rows in order, whichever run each came from.
    #[test]
    fn entry_rows_read_flat_across_their_runs() {
        let row = |text: &str| TranscriptRow {
            line: Line::from(text.to_string()),
            target: None,
        };
        let mut rows = EntryRows::from(vec![row("a")]);
        rows.share(vec![row("b"), row("c")].into());
        rows.push(row("d"));
        rows.insert_front(row("z"));
        let mut tail = EntryRows::default();
        tail.extend([row("e")]);
        rows.append(tail);
        let text = |rows: &[TranscriptRow]| {
            rows.iter()
                .map(|r| rendered_text(&r.line))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows.get(2).map(|r| rendered_text(&r.line)).as_deref(),
            Some("b")
        );
        assert_eq!(
            rows.get(5).map(|r| rendered_text(&r.line)).as_deref(),
            Some("e")
        );
        assert!(rows.get(6).is_none());
        assert_eq!(text(&rows.into_vec()), ["z", "a", "b", "c", "d", "e"]);
    }

    /// The whole point of the cut-before-wrap: a collapsed row keeps
    /// four lines, so wrapping 16 KiB to get them is 99% waste.
    #[test]
    fn detail_rows_cut_their_source_before_wrapping_and_still_say_there_is_more() {
        let long = "x".repeat(16 * 1024);
        let (source, cut) = detail_source_lines(long.lines(), 4, 20);
        assert!(cut, "there is more than four rows' worth");
        assert_eq!(source.len(), 1);
        assert_eq!(
            source[0].chars().count(),
            4 * 20 + 1,
            "just enough to fill four rows and prove a fifth exists"
        );

        let many = (0..500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (source, cut) = detail_source_lines(many.lines(), 4, 20);
        assert!(cut);
        assert_eq!(source.len(), 5);

        // Nothing cut when it all fits, and the empty case still has a
        // line to draw.
        let (source, cut) = detail_source_lines("a\nb".lines(), 4, 20);
        assert_eq!(source, vec!["a".to_string(), "b".to_string()]);
        assert!(!cut);
        let (source, cut) = detail_source_lines("".lines(), 4, 20);
        assert_eq!(source, vec![String::new()]);
        assert!(!cut);

        // And the rendered block is honest about it: four rows, the
        // last one the affordance that opens the rest.
        let rows = tool_detail_rows("args", &long, 60, 0, 4, false, None);
        assert_eq!(rows.len(), 4);
        assert!(rendered_text(&rows[3].line).contains("… more"));
    }

    /// A `+` in front of a reasoning row that has no click target is a
    /// promise the transcript cannot keep — the nested previews under
    /// an agent carry no id, by design.
    #[test]
    fn a_reasoning_row_without_a_click_target_advertises_nothing() {
        let now = std::time::Instant::now();
        let nested = Line_::Thought {
            id: String::new(),
            text: "reasoning".into(),
            complete: false,
            expanded: false,
        };
        let groups = std::collections::HashSet::new();
        let entries = transcript_entries(std::slice::from_ref(&nested), &groups);
        let rows = transcript_entry_rows(&entries[0], &groups, 80, now, now, true);
        assert!(rows.iter().all(|row| row.target.is_none()));
        let text = rendered_text(&rows[0].line);
        assert!(!text.contains('+'), "{text}");
        assert!(!text.contains('▸') && !text.contains('▾'), "{text}");
    }

    #[test]
    fn hover_underline_marks_content_and_skips_structure() {
        let mut line = Line::from(vec![
            Span::raw("  └─ "),
            Span::raw("read"),
            Span::raw(" main.rs"),
        ]);
        underline_content_spans(&mut line);

        assert!(
            !line.spans[0]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "branch glyphs and indent stay bare"
        );
        assert!(
            line.spans[1]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );
        assert!(
            line.spans[2]
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );
    }

    #[test]
    fn the_transcript_tail_keeps_a_blank_row_off_the_input() {
        let mut cache = TranscriptRenderCache::default();
        let lines = vec![Line_::assistant("done".into())];
        let expanded = std::collections::HashSet::new();
        let now = std::time::Instant::now();
        cache.update(&lines, &expanded, 1, 40, now, now);

        let rows = cache.visible_rows(0, 10, &[]);
        let text = rows
            .iter()
            .map(|row| rendered_text(&row.line))
            .collect::<Vec<_>>();

        assert!(text.first().unwrap().contains("done"), "{text:?}");
        assert_eq!(
            text.last().map(String::as_str),
            Some(""),
            "the answer hugs the input box: {text:?}"
        );
        // The padding is real content, so scrolling can reach it.
        assert_eq!(cache.row_count(), rows.len());

        // It sits below the activity rows, not above them.
        let busy = cache.visible_rows(0, 10, &[Line::raw("thinking…")]);
        let busy_text = busy
            .iter()
            .map(|row| rendered_text(&row.line))
            .collect::<Vec<_>>();
        assert_eq!(
            busy_text.last().map(String::as_str),
            Some(""),
            "{busy_text:?}"
        );
        assert!(
            busy_text[busy_text.len() - 2].contains("thinking"),
            "{busy_text:?}"
        );
    }

    #[test]
    fn tool_diff_rows_truncate_and_expand() {
        let diff: Vec<diff::DiffLine> = (0..12)
            .map(|index| diff::DiffLine {
                kind: diff::DiffKind::Added,
                text: format!("added line {index}"),
            })
            .collect();
        let limited = tool_diff_rows(&diff, "diff", 80, 4, 8, None);
        assert_eq!(limited.len(), 8);
        assert!(rendered_text(&limited.last().unwrap().line).contains("… more"));
        assert!(
            !limited
                .iter()
                .any(|row| rendered_text(&row.line).contains("added line 11"))
        );

        let full = tool_diff_rows(&diff, "diff", 80, 4, usize::MAX, None);
        assert_eq!(full.len(), 12);
        assert!(
            full.iter()
                .any(|row| rendered_text(&row.line).contains("added line 11"))
        );
        assert!(
            !full
                .iter()
                .any(|row| rendered_text(&row.line).contains("… more"))
        );
    }

    fn finished_tool(id: &str, name: &str, arguments: &str) -> Line_ {
        Line_::Tool {
            id: id.into(),
            group_id: "g".into(),
            name: name.into(),
            kind: ToolKind::Tool,
            arguments: arguments.into(),
            argument_detail: String::new(),
            diff: Vec::new(),
            tail: String::new(),
            result: None,
            state: ToolState::Succeeded,
            progress: ToolProgress::None,
            expanded: false,
            full: false,
            child_lines: Vec::new(),
            child_group: 0,
            child_running: false,
            child_session_id: None,
        }
    }

    /// The publish site bounds a live result at 16 KiB before the row
    /// ever sees it (crates/ilar/src/agent/turn.rs); the row must not
    /// cut further. A restored row is handed the whole redacted result,
    /// and cutting it here again made anything past 16 KiB permanently
    /// unreadable in the TUI while the web served it whole.
    #[test]
    fn a_finished_row_keeps_a_result_past_the_16_kib_detail_cut() {
        let mut lines = vec![finished_tool("call-1", "bash", "")];
        if let Line_::Tool { state, .. } = &mut lines[0] {
            *state = ToolState::Running;
        }
        let long = "0123456789abcde\n".repeat(4_096); // 64 KiB of result
        assert!(long.chars().count() > ilar::text::MAX_DETAIL_CHARS);
        finish_tool_row(&mut lines, "call-1", false, &long, &None);

        let Line_::Tool {
            result: Some(result),
            ..
        } = &lines[0]
        else {
            panic!("the row must have settled: {lines:?}");
        };
        assert!(!result.contains("output truncated"), "{result:?}");
        assert_eq!(result.lines().count(), 4_096);
    }

    /// The keep is a memory cap, not unbounded: past 256 KiB the row
    /// cuts with the same marker every other bound uses.
    #[test]
    fn a_kept_result_is_still_bounded_in_memory() {
        let mut lines = vec![finished_tool("call-1", "bash", "")];
        if let Line_::Tool { state, .. } = &mut lines[0] {
            *state = ToolState::Running;
        }
        let oversized = "x".repeat(MAX_KEPT_RESULT_CHARS + 10_000);
        finish_tool_row(&mut lines, "call-1", false, &oversized, &None);

        let Line_::Tool {
            result: Some(result),
            ..
        } = &lines[0]
        else {
            panic!("the row must have settled: {lines:?}");
        };
        assert_eq!(result.chars().count(), MAX_KEPT_RESULT_CHARS);
        assert!(result.ends_with("… output truncated"), "{result:?}");
    }

    /// Replay draws a child's compaction; live dropped the event, so a
    /// child that compacted mid-run showed nothing. The row is the same
    /// one the root's own live path pushes (app.rs, `Compacted`).
    #[test]
    fn a_child_compaction_shows_live_like_it_does_on_replay() {
        let mut lines = Vec::new();
        let mut group = 0u64;
        let _ = apply_child_loop_event(
            &mut lines,
            &mut group,
            "scope",
            &LoopEvent::Compacted {
                context_tokens: 9_000,
                summary: "child decisions retained".into(),
            },
        );

        assert_eq!(
            lines,
            vec![Line_::System(
                "transcript compacted\nchild decisions retained".into()
            )]
        );
    }

    /// Sibling rows in a group pad their names to the widest among
    /// them — the exact cost of alignment, not a fixed column.
    #[test]
    fn grouped_tool_rows_align_to_their_widest_sibling() {
        let calls = [
            finished_tool("t1", "bash", "cargo test"),
            finished_tool("t2", "webfetch", "https://x"),
        ];
        let group = TranscriptEntry::ToolGroup {
            id: "g".into(),
            calls: &calls,
            expanded: true,
            child: false,
        };

        let now = std::time::Instant::now();
        let rows = transcript_entry_rows(
            &group,
            &std::collections::HashSet::new(),
            120,
            now,
            now,
            false,
        );
        let rendered: Vec<String> = rows.iter().map(|row| rendered_text(&row.line)).collect();
        let bash = rendered
            .iter()
            .find(|row| row.contains("bash") && !row.starts_with("tools"))
            .unwrap();
        let fetch = rendered
            .iter()
            .find(|row| row.contains("webfetch") && !row.starts_with("tools"))
            .unwrap();

        // Both check marks land in the same column: bash is padded by
        // exactly the four characters webfetch is longer.
        assert_eq!(bash.find('✓'), fetch.find('✓'), "{bash:?} vs {fetch:?}");
        assert!(bash.contains("bash     ✓"), "{bash}");
        assert!(fetch.contains("webfetch ✓"), "{fetch}");
    }

    /// A collapsed group used to hide the one call that failed behind
    /// "3 calls · 1 failed": the failure is the reason to look, so it
    /// stays on screen, with the error's first line after the args.
    #[test]
    fn a_collapsed_group_keeps_the_failed_call_and_its_error() {
        let mut calls = [
            finished_tool("t1", "bash", "cargo test"),
            finished_tool("t2", "read", "missing.rs"),
        ];
        if let Line_::Tool { state, result, .. } = &mut calls[1] {
            *state = ToolState::Failed;
            *result = Some("read missing.rs: no such file\nsecond line".into());
        }
        let group = TranscriptEntry::ToolGroup {
            id: "g".into(),
            calls: &calls,
            expanded: false,
            child: false,
        };

        let now = std::time::Instant::now();
        let rows = transcript_entry_rows(
            &group,
            &std::collections::HashSet::new(),
            120,
            now,
            now,
            false,
        );
        let rendered: Vec<String> = rows.iter().map(|row| rendered_text(&row.line)).collect();
        assert!(
            rendered.iter().any(|row| row.contains("1 failed")),
            "{rendered:?}"
        );
        // Skipping the group header, which now names every call it
        // holds — the row is what has to survive the fold.
        let failed = rendered
            .iter()
            .find(|row| row.contains("read") && !row.starts_with("tools"))
            .unwrap_or_else(|| panic!("the failed call must stay visible: {rendered:?}"));
        assert!(failed.contains("missing.rs"), "{failed}");
        assert!(failed.contains("no such file"), "{failed}");
        assert!(!failed.contains("second line"), "{failed}");
        // Said once: the row's own columns carry "read" and the path.
        assert_eq!(failed.matches("missing.rs").count(), 1, "{failed}");
        // The calls that worked are still folded away.
        assert!(
            !rendered.iter().any(|row| row.contains("cargo test")),
            "{rendered:?}"
        );
    }

    /// A write that replaced a file paints its whole body `+`; only the
    /// label distinguishes that from creating one.
    #[test]
    fn a_write_that_replaced_a_file_is_labelled_a_rewrite() {
        assert_eq!(
            diff_label("write", Some("overwrote f.rs (12 bytes, was 40)")),
            "rewrite"
        );
        assert_eq!(diff_label("write", Some("wrote f.rs (12 bytes)")), "diff");
        assert_eq!(diff_label("write", None), "diff");
        assert_eq!(diff_label("edit", Some("overwrote f.rs")), "diff");
    }

    /// A failed row with nothing recorded has no error line to show;
    /// the row must not grow a stray separator — and it must not be
    /// pinned open in a collapsed group either, which is what an
    /// aborted turn leaves behind by the dozen.
    #[test]
    fn a_failed_row_without_a_result_shows_only_its_args() {
        assert_eq!(
            failure_note(ToolState::Failed, Some("  \n read x: boom \n more")),
            Some("read x: boom".to_string())
        );
        assert_eq!(failure_note(ToolState::Failed, None), None);
        assert_eq!(failure_note(ToolState::Failed, Some("   ")), None);
        assert_eq!(failure_note(ToolState::Succeeded, Some("fine")), None);

        let mut swept = finished_tool("t", "bash", "cargo test");
        if let Line_::Tool { state, .. } = &mut swept {
            *state = ToolState::Failed;
        }
        assert!(
            !tool_survives_collapse(&swept),
            "a row swept to failed by an abort has nothing to add"
        );
    }

    /// The row's own columns already name the tool and the path the
    /// error repeats: `read ▸ missing.rs · read missing.rs: boom`.
    #[test]
    fn the_row_note_drops_the_prefix_the_row_already_shows() {
        assert_eq!(
            row_failure_note(
                "read",
                ToolState::Failed,
                Some("read missing.rs: no such file")
            ),
            Some("no such file".to_string())
        );
        assert_eq!(
            row_failure_note("bash", ToolState::Failed, Some("bash: cancelled")),
            Some("cancelled".to_string())
        );
        // Nothing to strip: an error that does not name its tool, and a
        // one-word one with no message after a colon, both stand.
        assert_eq!(
            row_failure_note("task", ToolState::Failed, Some("subagent went missing")),
            Some("subagent went missing".to_string())
        );
        assert_eq!(
            row_failure_note("read", ToolState::Failed, Some("read failed")),
            Some("read failed".to_string())
        );
    }

    #[test]
    fn transcript_markdown_renders_all_line_kinds() {
        let lines = vec![
            Line_::user("fix the bug".into()),
            Line_::Thought {
                id: "thought:1".into(),
                text: "check the parser\nthen the lexer".into(),
                complete: true,
                expanded: false,
            },
            Line_::Tool {
                id: "t1".into(),
                group_id: "g".into(),
                name: "bash".into(),
                kind: ToolKind::Tool,
                arguments: "cargo test".into(),
                argument_detail: String::new(),
                diff: Vec::new(),
                tail: String::new(),
                result: Some("all green".into()),
                state: ToolState::Succeeded,
                progress: ToolProgress::None,
                expanded: false,
                full: false,
                child_lines: Vec::new(),
                child_group: 0,
                child_running: false,
                child_session_id: None,
            },
            Line_::assistant("Fixed it.".into()),
            Line_::System("switched to zai/glm-5.3".into()),
        ];
        let markdown = transcript_markdown("abcd1234-rest", &lines);
        assert!(markdown.starts_with("# ilar session abcd1234-rest"));
        assert!(markdown.contains("## You\n\nfix the bug"), "{markdown}");
        assert!(markdown.contains("> check the parser\n> then the lexer"));
        assert!(markdown.contains("- `bash` cargo test\n"));
        assert!(markdown.contains("```\nall green\n```"));
        assert!(markdown.contains("## ilar\n\nFixed it."));
        assert!(markdown.contains("*switched to zai/glm-5.3*"));
    }

    #[test]
    fn agent_reply_previews_are_bounded_tails() {
        // Short replies pass through untouched.
        assert_eq!(preview_tail("done"), "done");
        // Long replies show only the last lines, marked truncated.
        let long: String = (0..30)
            .map(|index| format!("finding number {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = preview_tail(&long);
        assert!(preview.starts_with("… "), "{preview}");
        assert!(preview.contains("finding number 29"), "{preview}");
        assert!(!preview.contains("finding number 5"), "{preview}");

        // A live child with a long reply previews bounded in the parent.
        let child = vec![Line_::assistant(long.clone())];
        let previewed = agent_live_preview(&child);
        let Some(Line_::Assistant { text, .. }) = previewed.first() else {
            panic!("assistant preview expected: {previewed:?}");
        };
        assert!(text.lines().count() <= 3, "{text}");
    }

    #[test]
    fn transcript_uses_neutral_body_text_and_distinct_reasoning_color() {
        let now = std::time::Instant::now();
        let assistant =
            transcript_entry_lines(&Line_::assistant("plain response".into()), 80, now, now);
        assert_eq!(assistant[0].spans[0].style.fg, Some(theme::ASSISTANT));
        assert_eq!(assistant[0].spans[1].style.fg, Some(theme::PRIMARY));

        let user = transcript_entry_lines(&Line_::user("plain request".into()), 80, now, now);
        assert_eq!(user[0].spans[0].style.fg, Some(theme::USER));
        assert_eq!(user[0].spans[1].style.fg, Some(theme::PRIMARY));

        let thought = transcript_entry_lines(
            &Line_::Thought {
                id: String::new(),
                text: "Inspecting state".into(),
                complete: true,
                expanded: false,
            },
            80,
            now,
            now,
        );
        assert_eq!(thought[0].spans[0].style.fg, Some(theme::REASONING));
        assert_ne!(theme::REASONING, theme::WAITING);
    }

    /// Chrome that appears on every row must not be the loudest thing on
    /// the screen. The label keeps the hue because it is short; the title
    /// is text and reads as text.
    #[test]
    fn repeated_chrome_spends_its_colour_sparingly() {
        let now = std::time::Instant::now();
        let thought = transcript_entry_lines(
            &Line_::Thought {
                id: String::new(),
                text: "Inspecting state".into(),
                complete: true,
                expanded: false,
            },
            80,
            now,
            now,
        );
        assert!(rendered_text(&thought[0]).contains("Inspecting state"));
        assert_eq!(thought[0].spans[1].style.fg, Some(theme::SECONDARY));

        // A group of calls that all worked is scaffolding; one that failed
        // is not.
        let called = ["read".to_string(), "read".to_string(), "grep".to_string()];
        let succeeded = tool_group_line(3, &called, 0, 0, false, 80);
        // The names, not just the count: a folded group used to say
        // "3 calls ✓" and nothing about what it called.
        let text = rendered_text(&succeeded);
        assert!(text.contains("read ×2, grep"), "{text}");
        assert!(
            succeeded
                .spans
                .iter()
                .all(|span| span.style.fg == Some(MUTED)),
            "{succeeded:?}"
        );
        let failed = tool_group_line(3, &called, 0, 1, false, 80);
        assert!(
            failed.spans.iter().any(|span| span.style.fg == Some(ERROR)),
            "{failed:?}"
        );
    }

    /// A diff tint that stops at the last character reads as a highlighter
    /// pen; the band has to reach the margin.
    #[test]
    fn diff_tints_reach_the_margin() {
        let rows = tool_diff_rows(
            &[
                diff::DiffLine {
                    kind: diff::DiffKind::Added,
                    text: "let x = 1;".into(),
                },
                diff::DiffLine {
                    kind: diff::DiffKind::Context,
                    text: "unchanged".into(),
                },
            ],
            "diff",
            60,
            0,
            10,
            None,
        );
        let added = &rows[0].line;
        assert_eq!(
            added.spans.last().unwrap().style.bg,
            Some(theme::DIFF_ADD_BG)
        );
        let context = &rows[1].line;
        assert!(
            context.spans.iter().all(|span| span.style.bg.is_none()),
            "unchanged rows stay untinted: {context:?}"
        );
    }

    #[test]
    fn markdown_tables_use_the_transcript_content_width() {
        let now = std::time::Instant::now();
        let rows = transcript_entry_lines(
            &Line_::assistant(
                "| Phase | Estimate |\n| --- | ---: |\n| Signed-device testing | 1–2 weeks |"
                    .into(),
            ),
            26,
            now,
            now,
        );
        let rendered = rows.iter().map(rendered_text).collect::<Vec<_>>();

        assert!(rendered.iter().all(|line| line.width() <= 26));
        assert!(rendered.iter().any(|line| line.contains("Phase:")));
        assert!(!rendered.iter().any(|line| line.contains("---")));
    }

    #[test]
    fn thought_tails_are_bounded() {
        let mut text = String::new();
        append_thought_tail(&mut text, &"x".repeat(MAX_THOUGHT_CHARS + 500));
        assert!(text.len() <= MAX_THOUGHT_CHARS + '…'.len_utf8());
        assert!(text.starts_with('…'));
        // Multi-byte boundary safety.
        let mut unicode = String::new();
        append_thought_tail(&mut unicode, &"é".repeat(MAX_THOUGHT_CHARS));
        assert!(unicode.starts_with('…'));
        assert!(unicode.ends_with('é'));
    }

    /// A subagent's reasoning is the same unbounded stream the parent's
    /// is: without the cap a long-running child grows its Thought row
    /// without limit.
    #[test]
    fn child_reasoning_summaries_are_bounded_like_the_parents() {
        let mut lines = Vec::new();
        let mut group = 0u64;
        for _ in 0..4 {
            let _ = apply_child_loop_event(
                &mut lines,
                &mut group,
                "call-1",
                &LoopEvent::ReasoningSummaryDelta("x".repeat(MAX_THOUGHT_CHARS / 2)),
            );
        }

        let Some(Line_::Thought { text, .. }) = lines.last() else {
            panic!("a child thought row: {lines:?}");
        };
        assert!(
            text.len() <= MAX_THOUGHT_CHARS + '…'.len_utf8(),
            "child thought grew to {} bytes",
            text.len()
        );
    }

    /// Call ids repeat across a long child transcript; an event is about
    /// the row that is live, not the first one that ever wore the id.
    #[test]
    fn child_tool_events_land_on_the_newest_row_with_that_id() {
        let mut lines = vec![finished_tool("call-1", "read", "stale")];
        let mut group = 0u64;
        let _ = apply_child_loop_event(
            &mut lines,
            &mut group,
            "scope",
            &LoopEvent::ToolStarted {
                id: "call-1".into(),
                name: "read".into(),
            },
        );
        let _ = apply_child_loop_event(
            &mut lines,
            &mut group,
            "scope",
            &LoopEvent::ToolArguments {
                id: "call-1".into(),
                arguments: "live".into(),
            },
        );

        let arguments = lines
            .iter()
            .map(|line| match line {
                Line_::Tool { arguments, .. } => arguments.as_str(),
                _ => "",
            })
            .collect::<Vec<_>>();
        assert_eq!(arguments, ["stale", "live"], "{lines:?}");
    }

    #[test]
    fn tool_rows_never_exceed_their_width() {
        for width in 0..=100 {
            let line = tool_line(
                "extremely-long-tool-name",
                &ToolKind::Tool,
                "👩‍💻 /very/long/path/to/a/file with arguments",
                ToolState::Succeeded,
                width,
                std::time::Duration::ZERO,
                ToolProgress::None,
                std::time::Instant::now(),
            );
            let rendered = rendered_text(&line);
            assert!(
                UnicodeWidthStr::width(rendered.as_str()) <= width as usize,
                "width {width}: {rendered:?}"
            );
            let now = std::time::Instant::now();
            let progress = tool_line(
                "write",
                &ToolKind::Tool,
                "👩‍💻 /very/long/path/to/a/file",
                ToolState::Running,
                width,
                std::time::Duration::ZERO,
                ToolProgress::Receiving {
                    received_bytes: u64::MAX,
                    last_data: now - std::time::Duration::from_secs(30),
                },
                now,
            );
            let rendered = rendered_text(&progress);
            assert!(
                UnicodeWidthStr::width(rendered.as_str()) <= width as usize,
                "progress width {width}: {rendered:?}"
            );
        }
    }
}
