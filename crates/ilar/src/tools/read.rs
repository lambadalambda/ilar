//! read: file contents with line numbers, offset/limit windowing,
//! size caps.

use serde::Deserialize;
use std::fmt::Write as _;
use std::io::BufRead;
use std::sync::atomic::Ordering;

use super::{
    SeenFiles, Tool, ToolConcurrency, ToolContext, ToolFuture, ToolOutput, WorkspaceAccess,
    parse_input,
};
use crate::text::truncate_bytes;

const MAX_LINES: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Room kept for the closing marker, so it never has to cut lines the
/// numbers it carries were computed from. Two notes can land there at
/// once: a cut line and a continue offset.
const MARKER_RESERVE: usize = 400;
/// Past this size the rest of the file is not counted for the marker:
/// a window of a multi-gigabyte log should not cost a pass over it.
const MAX_COUNTED_BYTES: u64 = 64 * 1024 * 1024;

/// On-disk ceiling for an image the result may carry, checked before
/// the file is read whole. Tighter than the ingest cap
/// ([`crate::image::MAX_IMAGE_FILE_BYTES`]) on purpose: a tool result
/// is something the model asked for in passing, and a description is
/// an answer too. It bounds the bytes, not the picture — a header
/// inside this budget can still declare a machine's worth of pixels,
/// which is [`crate::image::MAX_IMAGE_PIXELS`]'s business, at the one
/// moment the decoder knows the size and has allocated nothing.
/// Downscaling happens after both, and the decoded result still has to
/// fit [`super::MAX_RESULT_IMAGE_BYTES`].
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

pub struct ReadTool;

#[cfg(test)]
#[tokio::test]
async fn astra_reads_audio_without_printing_the_payload() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sample.wav"), b"RIFF\0\0\0\0WAVEdata").unwrap();
    let mut ctx = ToolContext::root(dir.path().to_owned());
    ctx.media = true;
    let output = ReadTool
        .run(serde_json::json!({"path":"sample.wav"}), ctx)
        .await;
    assert!(output.media.is_some());
    assert!(!output.content.contains("base64"));
}

#[derive(Deserialize)]
struct Input {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &'static str {
        "Read a text file. Returns numbered lines (N→line). Use offset/limit \
         for large files. Binary files (images, archives, executables) return \
         a one-line description instead of their bytes; when the session's \
         model accepts images, reading a small enough image file attaches \
         the image itself alongside that description."
    }

    fn concurrency(&self) -> ToolConcurrency {
        ToolConcurrency::Concurrent
    }
    fn workspace_access(&self) -> WorkspaceAccess {
        WorkspaceAccess::ReadOnly
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "sandbox": super::sandbox_grants::schema(),
                "path": {"type": "string", "description": super::PATH_DESCRIPTION},
                "offset": {"type": "integer", "description": "1-based line to start at"},
                "limit": {"type": "integer", "description": "Max lines to return, at most 2000 (the default)"}
            },
            "required": ["path"]
        })
    }

    fn run(&self, input: serde_json::Value, ctx: ToolContext) -> ToolFuture {
        Box::pin(async move {
            if ctx.sandbox.enabled || input.get("sandbox").is_some() {
                return super::file_worker::run("read", input, &ctx).await;
            }
            let input: Input = match parse_input(input, "read") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let path = ctx.cwd.join(&input.path);
            if path.is_dir() {
                return ToolOutput::error(format!(
                    "read {}: is a directory; list it with glob, then read a file in it",
                    input.path
                ));
            }
            if input.limit == Some(0) {
                return ToolOutput::error("read: limit is at least 1; omit it for the default");
            }
            let start = input.offset.unwrap_or(1).max(1);
            let limit = input.limit.unwrap_or(MAX_LINES).min(MAX_LINES);
            let vision = ctx.vision;
            let seen_files = ctx.seen_files.clone();
            match super::blocking_scan(move |cancelled| {
                if ctx.media
                    && let Some(output) = crate::provider::media::read(&path)
                {
                    return output;
                }
                read_window(
                    &path,
                    &input.path,
                    start,
                    limit,
                    vision,
                    &seen_files,
                    &cancelled,
                )
            })
            .await
            {
                Ok(output) => output,
                Err(error) => ToolOutput::error(format!("read: worker failed: {error}")),
            }
        })
    }
}

fn read_window(
    path: &std::path::Path,
    display_path: &str,
    start: usize,
    limit: usize,
    vision: bool,
    seen_files: &SeenFiles,
    cancelled: &std::sync::atomic::AtomicBool,
) -> ToolOutput {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return ToolOutput::error(format!("read {display_path}: {error}")),
    };
    let total_bytes = file.metadata().map(|meta| meta.len()).ok();
    let mut reader = std::io::BufReader::with_capacity(super::binary::SNIFF_BYTES, file);
    match sniff_binary(&mut reader, path, display_path, total_bytes, vision) {
        Ok(Some(output)) => return output,
        Ok(None) => {}
        Err(error) => return ToolOutput::error(format!("read {display_path}: {error}")),
    }
    let mut line_number = 0_usize;
    let mut emitted = 0_usize;
    let mut out = String::new();
    let mut reached_eof = false;
    let mut truncated = false;
    // The line the budget cut in half, and how much of it survived: an
    // offset cannot reach the rest of it, so the marker has to say so.
    let mut cut: Option<(usize, usize)> = None;
    let budget = MAX_OUTPUT_BYTES - MARKER_RESERVE;

    loop {
        if cancelled.load(Ordering::Acquire) {
            return ToolOutput::error("read: cancelled");
        }
        let next_number = line_number + 1;
        let selected = next_number >= start && emitted < limit;
        let prefix_overhead = next_number.to_string().len() + "→\n".len();
        let keep = if selected {
            budget
                .saturating_sub(out.len())
                .saturating_sub(prefix_overhead)
        } else {
            0
        };
        let line = match read_line_prefix(&mut reader, keep, cancelled) {
            Ok(Some(line)) => line,
            Ok(None) => {
                reached_eof = true;
                break;
            }
            Err(error) => return ToolOutput::error(format!("read {display_path}: {error}")),
        };
        line_number = next_number;
        if line_number < start {
            continue;
        }
        if emitted >= limit {
            truncated = true;
            break;
        }
        if line.truncated && emitted > 0 {
            // What is left of the budget cut this line, not the line's
            // own length: half of it is worse than none, and the marker
            // below points the continue offset *at* it, so the next
            // window opens with the whole line.
            truncated = true;
            break;
        }
        let mut text = String::from_utf8_lossy(&line.prefix).into_owned();
        truncate_bytes(&mut text, keep);
        let _ = writeln!(out, "{line_number}→{}", text.trim_end_matches('\r'));
        emitted += 1;
        if line.truncated {
            // A whole window went into one line and did not finish it:
            // no offset reaches the rest, so the marker says so instead
            // of letting a prefix read as the line.
            cut = Some((line_number, text.len()));
        }
        if line.truncated || out.len() >= budget {
            truncated = true;
            break;
        }
    }

    if line_number == 0 && reached_eof {
        seen_files.record_from_disk(path);
        return ToolOutput::text(format!("(empty file: {display_path})"));
    }
    if emitted == 0 && reached_eof && start > line_number {
        return ToolOutput::error(format!(
            "read {display_path}: offset {start} is beyond end of file ({line_number} lines)"
        ));
    }
    // The model has now seen this version of the file — a window of it is
    // still a window of *this* version — which is what licenses an edit.
    // Binary reads deliberately do not get here: a one-line description
    // is nothing the model can match `old_string` against.
    seen_files.record_from_disk(path);
    if truncated {
        // The rest of the file is only counted, never kept: the marker
        // tells the model where it is and where to continue, which is
        // what a bare "(truncated)" left it guessing at — 3,156 times
        // over one weekend.
        let last_shown = start + emitted - 1;
        let total = if total_bytes.is_some_and(|bytes| bytes > MAX_COUNTED_BYTES) {
            None
        } else {
            match count_remaining_lines(&mut reader, line_number, cancelled) {
                Ok(total) => Some(total),
                Err(error) => return ToolOutput::error(format!("read {display_path}: {error}")),
            }
        };
        let continued = match total {
            // The cap landed on the last line: the window did reach the
            // end, and a "continue" would only run past it.
            Some(total) if last_shown >= total => None,
            Some(total) => Some(format!(
                "(truncated: showing lines {start}–{last_shown} of {total}; continue with offset {})\n",
                last_shown + 1
            )),
            // Uncounted, so "is there more?" is a peek at the reader
            // rather than a pass over the file. Without it an over-long
            // last line offered a continue offset past the end, one
            // line under a note saying the rest is unreachable.
            None if reader.fill_buf().is_ok_and(|rest| rest.is_empty()) => None,
            None => Some(format!(
                "(truncated: showing lines {start}–{last_shown}; the file is too large to count; continue with offset {})\n",
                last_shown + 1
            )),
        };
        // An offset window is line-granular, so the tail of a cut line
        // is unreachable through this tool: name the tool that can get
        // it rather than let the model read a prefix as the whole line.
        let cut = cut.map(|(line, kept)| {
            format!(
                "(line {line} cut at {}; the rest of that line is not reachable with offset — \
                 use bash with jq or cut)\n",
                crate::text::format_bytes(kept as u64)
            )
        });
        if cut.is_some() || continued.is_some() {
            let marker: String = std::iter::once("…\n".to_string())
                .chain(cut)
                .chain(continued)
                .collect();
            debug_assert!(marker.len() <= MARKER_RESERVE);
            out.push_str(&marker);
        }
    }
    ToolOutput::text(out)
}

/// Lines in the file, given `consumed` already read: streams the rest
/// without retaining it.
fn count_remaining_lines<R: BufRead>(
    reader: &mut R,
    consumed: usize,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<usize> {
    let mut total = consumed;
    while read_line_prefix(reader, 0, cancelled)?.is_some() {
        total += 1;
    }
    Ok(total)
}

/// Peeks the buffered head without consuming it; `Some` output means the
/// caller must not emit lines. Fires regardless of offset/limit —
/// windowing binary content is never useful, and an image is an image
/// whatever window was asked for.
///
/// In a vision session an image within [`MAX_IMAGE_BYTES`] comes back
/// attached to its description. Everything that can go wrong on that path
/// — a non-vision model, an oversized file, an image the intake refuses,
/// an unreadable second pass — falls back to a description rather than
/// an error: the model asked to read a file, and a one-line answer is
/// still an answer. A refused image's line says why, so a model that
/// wrote a broken PNG learns it.
fn sniff_binary<R: BufRead>(
    reader: &mut R,
    path: &std::path::Path,
    display_path: &str,
    total_bytes: Option<u64>,
    vision: bool,
) -> std::io::Result<Option<ToolOutput>> {
    let head = reader.fill_buf()?;
    // The description reports whatever size is known; without a stat
    // that is only the sniff window, which is a poor answer but still an
    // answer. The attachment guard below does not get that latitude.
    let reported_bytes = total_bytes.unwrap_or(head.len() as u64);
    let Some(description) = super::binary::describe(display_path, head, reported_bytes) else {
        return Ok(None);
    };
    if may_attach_image(vision, total_bytes)
        && let Some(attached) =
            super::binary::describe_image(display_path, head, reported_bytes, None)
        && let Ok(bytes) = std::fs::read(path)
    {
        match crate::image::intake(&bytes) {
            Ok(image) => {
                if let Some(output) = attached_output(attached, image) {
                    return Ok(Some(output));
                }
            }
            Err(why) => {
                if let Some(refused) =
                    super::binary::describe_image(display_path, head, reported_bytes, Some(&why))
                {
                    return Ok(Some(ToolOutput::text(refused)));
                }
            }
        }
    }
    Ok(Some(ToolOutput::text(description)))
}

/// Whether the result may carry the image itself. Attaching means
/// reading the whole file into memory before anything checks its size,
/// so a file that would not stat gets no attachment: with no length
/// there is nothing to weigh against [`MAX_IMAGE_BYTES`], and the guard
/// has to fail closed rather than trust the sniff window's length.
fn may_attach_image(vision: bool, total_bytes: Option<u64>) -> bool {
    vision && total_bytes.is_some_and(|bytes| bytes <= MAX_IMAGE_BYTES)
}

/// `None` when the per-result cap dropped the image: the text must not
/// promise an attachment the result no longer carries.
fn attached_output(description: String, image: crate::session::ImageContent) -> Option<ToolOutput> {
    let output = ToolOutput::text(description).with_images(vec![image]);
    (!output.images().is_empty()).then_some(output)
}

struct LinePrefix {
    prefix: Vec<u8>,
    truncated: bool,
}

fn read_line_prefix<R: BufRead>(
    reader: &mut R,
    keep: usize,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<Option<LinePrefix>> {
    let mut prefix = Vec::new();
    let mut saw_bytes = false;
    let mut truncated = false;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(saw_bytes.then_some(LinePrefix { prefix, truncated }));
        }
        saw_bytes = true;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |index| index + 1);
        let content = newline.map_or(&available[..consumed], |index| &available[..index]);
        let retained = content.len().min(keep.saturating_sub(prefix.len()));
        prefix.extend_from_slice(&content[..retained]);
        truncated |= retained < content.len();
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(Some(LinePrefix { prefix, truncated }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything from the closing "…" on — the marker and nothing of
    /// the body, however long the body's last line is.
    fn marker_of(content: &str) -> &str {
        content
            .rsplit_once("…\n")
            .map(|(_, marker)| marker)
            .unwrap_or("")
    }

    #[tokio::test]
    async fn a_directory_and_a_zero_limit_are_refused_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let ctx = || ToolContext::root(dir.path().to_path_buf());
        let out = ReadTool
            .run(serde_json::json!({"path": "src"}), ctx())
            .await;
        assert!(
            out.is_error && out.content.contains("list it with glob"),
            "{}",
            out.content
        );
        let out = ReadTool
            .run(serde_json::json!({"path": "a.txt", "limit": 0}), ctx())
            .await;
        assert!(
            out.is_error && out.content.contains("at least 1"),
            "{}",
            out.content
        );
    }

    /// A single minified line longer than the output budget used to come
    /// back with neither an ellipsis nor a marker: the model believed it
    /// had seen the whole file.
    #[tokio::test]
    async fn a_single_over_long_line_says_it_was_cut() {
        let dir = tempfile::tempdir().unwrap();
        let line = "x".repeat(MAX_OUTPUT_BYTES + 4096);
        std::fs::write(dir.path().join("big.json"), format!("{line}\n")).unwrap();
        let out = ReadTool
            .run(
                serde_json::json!({"path": "big.json"}),
                ToolContext::root(dir.path().to_path_buf()),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let tail = marker_of(&out.content);
        assert!(tail.contains("line 1 cut at"), "{tail}");
        assert!(tail.contains("bash"), "{tail}");
        // The window did reach the end of the file: there is no later
        // line to continue at, and the rest of line 1 is not reachable
        // with an offset anyway.
        assert!(!tail.contains("continue with offset"), "{tail}");
    }

    /// A long line in the middle used to be shown as a fragment and then
    /// skipped by "continue with offset K+1". It is left for the next
    /// window instead, and only a window that cannot hold it at all
    /// reports it as cut.
    #[tokio::test]
    async fn a_long_line_mid_file_is_left_for_the_next_window() {
        let dir = tempfile::tempdir().unwrap();
        let line = "y".repeat(MAX_OUTPUT_BYTES + 4096);
        std::fs::write(dir.path().join("mid.txt"), format!("head\n{line}\ntail\n")).unwrap();
        let read = async |offset: usize| {
            ReadTool
                .run(
                    serde_json::json!({"path": "mid.txt", "offset": offset}),
                    ToolContext::root(dir.path().to_path_buf()),
                )
                .await
        };

        let out = read(1).await;
        assert!(!out.is_error, "{}", out.content);
        // Line 1 alone, and the continue offset points *at* line 2.
        assert!(out.content.starts_with("1→head\n"), "{}", out.content);
        assert!(!out.content.contains("2→"), "{}", out.content);
        assert!(
            out.content
                .contains("lines 1–1 of 3; continue with offset 2"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("cut at"), "{}", out.content);

        // Asked for it directly, the over-long line says it was cut and
        // where the file goes on.
        let out = read(2).await;
        let tail = marker_of(&out.content);
        assert!(tail.contains("line 2 cut at"), "{tail}");
        assert!(tail.contains("continue with offset 3"), "{tail}");
    }

    /// The pre-decode size guard is the only thing between a malformed
    /// header and reading an arbitrarily large file into memory, and the
    /// size it checks comes from `file.metadata()`. When that fails the
    /// caller used to substitute the sniff window's length, which is
    /// always under the cap — so the guard has to refuse instead.
    #[test]
    fn an_unstatable_file_is_never_attached() {
        assert!(may_attach_image(true, Some(0)));
        assert!(may_attach_image(true, Some(MAX_IMAGE_BYTES)));
        assert!(!may_attach_image(true, Some(MAX_IMAGE_BYTES + 1)));
        assert!(
            !may_attach_image(true, None),
            "an unknown size must not pass the pre-decode cap"
        );
        // A text-only session attaches nothing whatever the size.
        assert!(!may_attach_image(false, Some(0)));
        assert!(!may_attach_image(false, None));
    }
}
