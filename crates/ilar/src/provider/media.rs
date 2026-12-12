//! Only the current turn owns media bytes. Never reopen a path from a transcript
//! or a model-generated video ID. Even sandbox reads supply a bounded snapshot.
use crate::tools::{Tool, ToolConcurrency, ToolContext, ToolFuture, ToolOutput, WorkspaceAccess};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    sync::Arc,
};

pub(super) const VIDEO_TOOL: &str = "video_read";
pub(crate) const BUDGET: usize = 48 << 20;
pub(crate) fn supported(model: &str) -> bool {
    model == "openai/gpt-6.3-astra"
}
const FILE_LIMIT: u64 = 10 << 20;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) enum Attachment {
    Audio(String),
    Video(String),
    Segment(Value),
}

impl Attachment {
    pub(crate) fn size(&self) -> usize {
        match self {
            Self::Audio(s) | Self::Video(s) => s.len(),
            Self::Segment(v) => {
                v["frames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f["image_url"].as_str())
                    .map(str::len)
                    .sum::<usize>()
                    + v["audio"]["audio_url"].as_str().map_or(0, str::len)
            }
        }
    }
}

pub(crate) fn read(path: &Path) -> Option<ToolOutput> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        "m4a" => Some("audio/mp4"),
        "ogg" => Some("audio/ogg"),
        "mp4" | "mov" | "mkv" | "webm" => None,
        _ => return None,
    };
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    if metadata.len() > FILE_LIMIT
        || file.take(FILE_LIMIT + 1).read_to_end(&mut bytes).ok()? > FILE_LIMIT as usize
    {
        return Some(ToolOutput::error(
            "Media exceeds 10 MiB. Trim the recording first.",
        ));
    }
    let valid = match ext.as_str() {
        "wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "mp3" => {
            bytes.starts_with(b"ID3") || matches!(bytes.as_slice(), [0xff,b,..] if b&0xe0==0xe0)
        }
        "ogg" => bytes.starts_with(b"OggS"),
        "mkv" | "webm" => bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        _ => matches!(bytes.get(4..8), Some(b"ftyp" | b"moov" | b"mdat" | b"wide")),
    };
    if !valid {
        return None;
    }
    let (kind, attachment) = if let Some(mime) = mime {
        (
            "audio",
            Attachment::Audio(format!("data:{mime};base64,{}", STANDARD.encode(bytes))),
        )
    } else {
        ("video", Attachment::Video(STANDARD.encode(bytes)))
    };
    let mut output = ToolOutput::text(format!("{ext} {kind} attached for this turn only."));
    output.media = Some(Box::new(attachment));
    Some(output)
}

#[derive(Default)]
pub struct TurnMedia {
    attachments: HashMap<String, Attachment>,
    bytes: usize,
    omit_video: bool,
    omit_audio: bool,
}

impl TurnMedia {
    /// Only retry when we can change the rejected request. Each fallback
    /// applies once and stays in effect for the rest of the turn.
    pub(crate) fn recover(&mut self, error: &str) -> bool {
        let Some(detail) = error.strip_prefix("HTTP 400 ") else {
            return false;
        };
        let detail = detail.to_ascii_lowercase();
        if !self.omit_video
            && (detail.contains("video_read") || detail.contains("input_video_reference"))
            && self
                .attachments
                .values()
                .any(|a| matches!(a, Attachment::Video(_)))
        {
            self.omit_video = true;
            return true;
        }
        if !self.omit_audio
            && (detail.contains("input_audio") || detail.contains("audio_too_large"))
            && self.attachments.values().any(|a| {
                matches!(a, Attachment::Audio(_))
                    || matches!(a, Attachment::Segment(s) if s["audio"].is_object())
            })
        {
            self.omit_audio = true;
            return true;
        }
        false
    }

    pub(crate) fn collect(&mut self, id: &str, output: &mut ToolOutput) {
        let Some(attachment) = output.media.take() else {
            return;
        };
        let size = attachment.size();
        if self.bytes + size > BUDGET {
            *output = ToolOutput::error("Media budget reached. Continue in a new turn.");
            return;
        }
        self.bytes += size;
        self.attachments.insert(id.to_owned(), *attachment);
    }

    pub(crate) fn video_tool(&self) -> Option<Arc<dyn Tool>> {
        let videos: HashMap<_, _> = self
            .attachments
            .iter()
            .filter_map(|(id, attachment)| match attachment {
                Attachment::Video(data) => Some((id.clone(), data.clone())),
                _ => None,
            })
            .collect();
        (!videos.is_empty()).then(|| Arc::new(VideoTool(videos, self.omit_audio)) as Arc<dyn Tool>)
    }

    pub(super) fn apply(&self, body: &mut Value, function_mode: bool) {
        let mut videos = std::collections::HashSet::new();
        let mut expired = std::collections::HashSet::new();
        let mut calls = HashMap::new();
        let mut items = Vec::new();
        for mut item in body["input"].take().as_array_mut().unwrap().drain(..) {
            let id = item["call_id"].as_str().unwrap_or_default().to_owned();
            if item["type"] == "function_call"
                && item["name"] == VIDEO_TOOL
                && let Ok(mut call) =
                    serde_json::from_str::<Value>(item["arguments"].as_str().unwrap_or_default())
                && call.get("execution").is_some()
                && let Some(kind @ ("video_read_call" | "video_metadata_call")) =
                    call["type"].as_str()
            {
                if function_mode
                    || !call["video_id"]
                        .as_str()
                        .is_some_and(|v| videos.contains(v))
                {
                    expired.insert(id);
                    continue;
                }
                calls.insert(id.clone(), format!("{kind}_output"));
                call["call_id"] = json!(id);
                item = call;
            } else if item["type"] == "function_call_output" {
                if expired.remove(&id) {
                    continue;
                }
                match self.attachments.get(&id) {
                    Some(Attachment::Audio(_)) if self.omit_audio => {
                        item["output"] =
                            json!("The provider rejected audio. Continue without the recording.");
                    }
                    Some(Attachment::Video(_) | Attachment::Segment(_)) if self.omit_video => {
                        item["output"] = json!(
                            "The provider rejected video. Continue without it or read still images instead."
                        );
                    }
                    Some(Attachment::Video(_)) if function_mode => {
                        videos.insert(id.clone());
                        item["output"] = json!(format!(
                            "Video attached. Use video_read with video_id {id} for metadata or timestamped frames. {}",
                            if self.omit_audio {
                                "Audio unavailable."
                            } else {
                                "Frames include matching audio when available."
                            }
                        ));
                    }
                    Some(Attachment::Segment(segment)) if function_mode => {
                        item["output"] = frame_output(segment, self.omit_audio);
                    }
                    Some(a @ (Attachment::Audio(_) | Attachment::Video(_))) => {
                        let part = match a {
                            Attachment::Audio(url) => json!({"type":"input_audio","audio_url":url}),
                            _ => {
                                videos.insert(id.clone());
                                json!({"type":"input_video_reference","execution":"client","video_id":id})
                            }
                        };
                        items.push(item);
                        item = json!({"role":"user","content":[part]});
                    }
                    attachment => {
                        if let Some(kind) = calls.remove(&id) {
                            let output = match attachment {
                                Some(Attachment::Segment(v)) => v.clone(),
                                _ => item["output"].take(),
                            };
                            item = json!({"type":kind,"execution":"client","call_id":id,"output":output});
                            if kind == "video_read_call_output" {
                                item["status"] = json!("completed");
                            }
                        }
                    }
                }
            }
            items.push(item);
        }
        body["input"] = Value::Array(items);
        if !videos.is_empty() {
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(if function_mode {
                    frame_tool()
                } else {
                    json!({"type":"video_read","execution":"client"})
                });
        }
    }
}

// ChatGPT rejects the native tool. Use ordinary image results instead.
fn frame_tool() -> Value {
    json!({"type":"function","name":VIDEO_TOOL,"strict":false,
    "description":"Read video metadata or sample up to 24 frames per call. Times in seconds.",
    "parameters":{"type":"object","required":["video_id","operation"],"properties":{
        "video_id":{"type":"string"},"operation":{"type":"string","enum":["metadata","frames"]},
        "start_seconds":{"type":"number","minimum":0},"end_seconds":{"type":"number","minimum":0},
        "fps":{"type":"number","minimum":0.01,"maximum":60}
    }}})
}

fn frame_output(segment: &Value, omit_audio: bool) -> Value {
    if segment.get("duration_seconds").is_some() {
        return Value::String(segment.to_string());
    }
    let mut parts: Vec<Value> = segment["frames"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|f| {
            [
                json!({"type":"input_text","text":format!("{} s", f["timestamp_seconds"])}),
                json!({"type":"input_image","image_url":f["image_url"]}),
            ]
        })
        .collect();
    let audio = &segment["audio"];
    if !omit_audio && let Some(url) = audio["audio_url"].as_str() {
        parts.push(
            json!({"type":"input_text","text":format!("Audio from {} s",audio["start_seconds"])}),
        );
        parts.push(json!({"type":"input_audio","audio_url":url}));
    }
    Value::Array(parts)
}

#[test]
fn video_rejection_removes_the_tool_and_attachment_once() {
    let mut media = TurnMedia::default();
    media
        .attachments
        .insert("movie".into(), Attachment::Video("private".into()));
    let error = "HTTP 400 Bad Request: Unsupported tool type: video_read";
    assert!(media.recover(error));
    assert!(!media.recover(error));
    for function_mode in [true, false] {
        let mut body = json!({"tools":[],"input":[{"type":"function_call_output","call_id":"movie","output":"video"}]});
        media.apply(&mut body, function_mode);
        assert_eq!(body["tools"], json!([]));
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert!(
            body["input"][0]["output"]
                .as_str()
                .unwrap()
                .contains("rejected")
        );
    }
}

#[test]
fn chatgpt_uses_a_function_and_timestamped_images() {
    let mut media = TurnMedia::default();
    media
        .attachments
        .insert("movie".into(), Attachment::Video("private".into()));
    media.attachments.insert(
        "segment".into(),
        Attachment::Segment(
            json!({"frames":[{"timestamp_seconds":2.5,"image_url":"data:image/jpeg;base64,abcd"}],"audio":{"start_seconds":2.5,"audio_url":"data:audio/wav;base64,abcd"}}),
        ),
    );
    let mut body = json!({"tools":[],"input":[
        {"type":"function_call_output","call_id":"movie","output":"video"},
        {"type":"function_call","name":"video_read","call_id":"segment","arguments":"{\"video_id\":\"movie\"}"},
        {"type":"function_call_output","call_id":"segment","output":"ok"}
    ]});
    media.apply(&mut body, true);
    assert_eq!(body["tools"][0]["type"], "function");
    assert!(!body.to_string().contains("input_video_reference"));
    let parts = &body["input"][2]["output"];
    assert_eq!(parts[0]["text"], "2.5 s");
    assert_eq!(parts[1]["type"], "input_image");
    assert_eq!(parts[3]["type"], "input_audio");
    assert!(media.recover("HTTP 400 Bad Request: invalid input_audio"));
    let mut retry =
        json!({"tools":[],"input":[{"type":"function_call_output","call_id":"segment"}]});
    media.apply(&mut retry, true);
    assert_eq!(retry["input"][0]["output"].as_array().unwrap().len(), 2);
}

#[test]
fn replay_sends_audio_and_metadata_but_not_the_original_video() {
    let mut media = TurnMedia::default();
    media
        .attachments
        .insert("movie".into(), Attachment::Video("private".into()));
    media.attachments.insert(
        "song".into(),
        Attachment::Audio("data:audio/wav;base64,abcd".into()),
    );
    media
        .attachments
        .insert("meta".into(), Attachment::Segment(json!({"width":320})));
    let call = json!({"type":"video_metadata_call","execution":"client","call_id":"meta","video_id":"movie"});
    let mut body = json!({"tools":[],"input":[
        {"type":"function_call_output","call_id":"song"},
        {"type":"function_call_output","call_id":"movie"},
        {"type":"function_call","name":"video_read","call_id":"meta","arguments":call.to_string()},
        {"type":"function_call_output","call_id":"meta"}
    ]});
    let mut expired = body.clone();
    TurnMedia::default().apply(&mut expired, false);
    assert!(!expired.to_string().contains("video_metadata_call"));
    assert_eq!(expired["input"].as_array().unwrap().len(), 2);
    media.apply(&mut body, false);
    assert!(!body.to_string().contains("private"));
    assert_eq!(body["tools"][0]["execution"], "client");
    let input = &body["input"];
    assert_eq!(input[1]["content"][0]["type"], "input_audio");
    assert_eq!(input[3]["content"][0]["video_id"], "movie");
    assert_eq!(input[4], call);
    assert_eq!(
        input[5],
        json!({"type":"video_metadata_call_output","execution":"client","call_id":"meta","output":{"width":320}})
    );
}

struct VideoTool(HashMap<String, String>, bool);
impl Tool for VideoTool {
    fn name(&self) -> &'static str {
        VIDEO_TOOL
    }
    fn description(&self) -> &'static str {
        "Inspect a video attached this turn"
    }
    fn input_schema(&self) -> Value {
        json!({})
    }
    fn concurrency(&self) -> ToolConcurrency {
        ToolConcurrency::Barrier
    }
    fn workspace_access(&self) -> WorkspaceAccess {
        WorkspaceAccess::None
    }
    fn run(&self, mut input: Value, ctx: ToolContext) -> ToolFuture {
        let soundtrack = !self.1 && input["operation"] == "frames";
        match input["operation"].as_str() {
            Some("metadata") => input["type"] = json!("video_metadata_call"),
            Some("frames") => {
                let start = input["start_seconds"].as_f64().unwrap_or(0.);
                let fps = input["fps"].as_f64().unwrap_or(1.).clamp(0.01, 60.);
                let end = input["end_seconds"].as_f64().unwrap_or(start + 12. / fps);
                if (end - start) * fps > 24. {
                    return Box::pin(async { ToolOutput::error("Request at most 24 frames.") });
                }
                input["type"] = json!("video_read_call");
                input["end_seconds"] = json!(end);
                input["modalities"] = if soundtrack {
                    json!(["frames", "audio"])
                } else {
                    json!(["frames"])
                };
                input["frames"] = json!({"fps":fps});
            }
            _ => {}
        }
        let data = input["video_id"]
            .as_str()
            .and_then(|id| self.0.get(id))
            .cloned();
        Box::pin(async move {
            let Some(data) = data else {
                return ToolOutput::error("Unknown video. Read the file again.");
            };
            let decoded = async {
                let dir = tempfile::tempdir()?;
                let mut file = tempfile::NamedTempFile::new_in(dir.path())?;
                file.write_all(&STANDARD.decode(data)?)?;
                let result = super::video::decode(file.path(), &input, ctx.sandbox.enabled).await;
                if soundtrack && result.is_err() {
                    // The sound track can end before the last frame.
                    input["modalities"] = json!(["frames"]);
                    return super::video::decode(file.path(), &input, ctx.sandbox.enabled).await;
                }
                result
            }
            .await;
            match decoded {
                Ok(result) => {
                    let mut output = ToolOutput::text("Video read completed for this turn.");
                    output.media = Some(Box::new(Attachment::Segment(result)));
                    output
                }
                Err(_) => ToolOutput::error(
                    "Cannot decode video. Check ffmpeg and ffprobe or request a shorter interval.",
                ),
            }
        })
    }
}
