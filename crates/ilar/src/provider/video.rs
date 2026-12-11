use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

// Allow only single-file demuxers. MOV external data references are off by default.
fn command(program: &str, sandbox: bool, path: &Path) -> Result<Command> {
    let mut cmd = if sandbox {
        let config = crate::sandbox::SandboxConfig {
            enabled: true,
            ..Default::default()
        };
        let mut cmd =
            crate::sandbox::command(path.parent().context("Missing video directory")?, &config)?;
        cmd.args(["-c", "exec \"$@\"", "decoder", program]);
        cmd
    } else {
        Command::new(program)
    };
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm",
        ]);
    Ok(cmd)
}

async fn run(cmd: &mut Command, limit: u64) -> Result<Vec<u8>> {
    let mut child = cmd.spawn().context("Cannot start video decoder")?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 <= limit,
        "Video output too large. Request a shorter interval."
    );
    ensure!(child.wait().await?.success(), "Cannot decode video");
    Ok(bytes)
}

fn rate(value: &Value) -> Option<f64> {
    let (n, d) = value.as_str()?.split_once('/')?;
    let fps = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
    (fps.is_finite() && fps > 0.).then_some(fps)
}

#[derive(Deserialize)]
struct Read {
    start_seconds: Option<f64>,
    end_seconds: Option<f64>,
    modalities: Vec<String>,
    frames: Option<Frames>,
}

#[derive(Deserialize)]
struct Frames {
    fps: f64,
    crop: Option<Crop>,
    size: Option<Size>,
}

#[derive(Deserialize)]
struct Crop {
    x: u32,
    y: u32,
    #[serde(flatten)]
    size: Size,
}

#[derive(Deserialize)]
struct Size {
    width: u32,
    height: u32,
}

impl Frames {
    fn filter(self, mut source: Size) -> Result<String> {
        let mut filter = format!("fps={}:start_time=0:round=up", self.fps);
        if let Some(Crop { x, y, size }) = self.crop {
            let (w, h) = (size.width, size.height);
            ensure!(
                w > 0
                    && h > 0
                    && x.checked_add(w).is_some_and(|n| n <= source.width)
                    && y.checked_add(h).is_some_and(|n| n <= source.height),
                "Invalid video crop"
            );
            filter.push_str(&format!(",crop={w}:{h}:{x}:{y}:exact=1"));
            source = size;
        }
        if let Some(size) = self.size {
            filter.push_str(&format!(",scale={}:{}", size.width, size.height));
            source = size;
        }
        let (w, h) = (source.width, source.height);
        ensure!(
            (1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 16_777_216,
            "Invalid video frame size"
        );
        Ok(filter)
    }
}

pub(super) async fn decode(path: &Path, call: &Value, sandbox: bool) -> Result<Value> {
    timeout(Duration::from_secs(30), decode_inner(path, call, sandbox))
        .await
        .context("Video decoding timed out")?
}

async fn decode_inner(path: &Path, call: &Value, sandbox: bool) -> Result<Value> {
    let path = tokio::fs::canonicalize(path).await?;
    ensure!(
        tokio::fs::metadata(&path).await?.is_file(),
        "Expected a local video file"
    );
    let entries = concat!(
        "format=duration:stream=codec_type,width,height,avg_frame_rate,",
        "r_frame_rate,duration:stream_disposition=attached_pic:stream_side_data=rotation"
    );
    let mut probe_cmd = command("ffprobe", sandbox, &path)?;
    probe_cmd
        .args(["-show_entries", entries, "-of", "json", "-i"])
        .arg(&path);
    let bytes = run(&mut probe_cmd, 256 << 10).await?;
    let probe: Value = serde_json::from_slice(&bytes)?;
    let streams = probe["streams"].as_array().context("No video streams")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .context("No video track")?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let mut size: Size = serde_json::from_value(video.clone())?;
    // FFmpeg auto-rotates frames before it applies the filter graph.
    if video["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["rotation"].as_i64().is_some_and(|r| r % 180 != 0))
    {
        std::mem::swap(&mut size.width, &mut size.height);
    }
    let duration = [&video["duration"], &probe["format"]["duration"]]
        .into_iter()
        .filter_map(|v| v.as_str()?.parse::<f64>().ok())
        .find(|t| t.is_finite() && *t > 0.)
        .context("Unknown video duration")?;
    if call["type"] == "video_metadata_call" {
        let fps = rate(&video["avg_frame_rate"])
            .or_else(|| rate(&video["r_frame_rate"]))
            .context("Unknown video frame rate")?;
        return Ok(
            json!({"duration_seconds":duration,"width":size.width,"height":size.height,"source_fps":fps,"has_audio":has_audio}),
        );
    }
    ensure!(call["type"] == "video_read_call", "Invalid video call");
    let read: Read = serde_json::from_value(call.clone())?;
    let start = read.start_seconds.unwrap_or(0.);
    let end = read.end_seconds.unwrap_or(duration).min(duration);
    ensure!(start >= 0. && start < end, "Invalid video interval");
    let segment = || -> Result<Command> {
        let mut cmd = command("ffmpeg", sandbox, &path)?;
        cmd.args([
            "-ss",
            &format!("{start:.6}"),
            "-t",
            &format!("{:.6}", end - start),
            "-i",
        ])
        .arg(&path);
        Ok(cmd)
    };
    let mut output = json!({});
    if read.modalities.iter().any(|m| m == "frames") {
        let frames = read.frames.context("Missing frame options")?;
        let fps = frames.fps;
        let count = ((end - start) * fps).ceil();
        ensure!(
            (0.000001..=240.).contains(&fps) && (1.0..=512.0).contains(&count),
            "Request fewer frames or a shorter interval"
        );
        let mut cmd = segment()?;
        cmd.args(["-map", "0:V:0", "-vf"])
            .arg(frames.filter(size)?)
            .arg("-frames:v")
            .arg(count.to_string())
            .args(["-q:v", "3", "-f", "mjpeg", "pipe:1"]);
        let jpeg = run(&mut cmd, 32 << 20).await?;
        let mut images = Vec::new();
        let mut remaining = jpeg.as_slice();
        while !remaining.is_empty() {
            let timestamp = start + images.len() as f64 / fps;
            if timestamp >= end {
                break;
            }
            let len = remaining
                .windows(2)
                .position(|w| w == [255, 217])
                .context("Incomplete video frame")?
                + 2;
            let (frame, rest) = remaining.split_at(len);
            images.push(json!({"timestamp_seconds":timestamp,"image_url":format!("data:image/jpeg;base64,{}",STANDARD.encode(frame))}));
            remaining = rest;
        }
        ensure!(!images.is_empty(), "No frames in this interval");
        output["frames"] = Value::Array(images);
    }
    if read.modalities.iter().any(|m| m == "audio") && has_audio {
        let mut cmd = segment()?;
        cmd.args(["-map", "0:a:0", "-ac", "1", "-ar", "16000"])
            .args(["-bitexact", "-f", "wav", "pipe:1"]);
        let mut wav = run(&mut cmd, 16 << 20).await?;
        // A pipe is not seekable. Fill in the RIFF and PCM lengths left unset by FFmpeg.
        let len = wav.len() as u32;
        ensure!(
            len >= 44 + 400 && &wav[36..40] == b"data",
            "Need at least 12.5 ms of audio"
        );
        wav[4..8].copy_from_slice(&(len - 8).to_le_bytes());
        wav[40..44].copy_from_slice(&(len - 44).to_le_bytes());
        output["audio"] = json!({"start_seconds":start,"audio_url":format!("data:audio/wav;base64,{}",STANDARD.encode(wav))});
    }
    ensure!(
        output["frames"].is_array() || output["audio"].is_object(),
        "Requested video modality unavailable"
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_a_cropped_interval_with_audio() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.mp4");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=8"])
            .args([
                "-f", "lavfi", "-i", "sine", "-t", "2", "-c:v", "mpeg4", "-c:a", "aac",
            ])
            .arg(&path)
            .status()
            .await;
        if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            return Ok(());
        }
        assert!(status?.success());
        let meta = decode(&path, &json!({"type":"video_metadata_call"}), false).await?;
        assert_eq!(
            meta,
            json!({"duration_seconds":2.0,"width":96,"height":64,"source_fps":8.0,"has_audio":true})
        );
        let output = decode(
            &path,
            &json!({
                "type":"video_read_call", "start_seconds":0.25, "end_seconds":1.25,
                "modalities":["frames","audio"], "frames":{"fps":2,
                    "crop":{"x":4,"y":4,"width":48,"height":32},"size":{"width":24,"height":16}}
            }),
            false,
        )
        .await?;
        let frames = output["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["timestamp_seconds"], 0.25);
        assert_eq!(frames[1]["timestamp_seconds"], 0.75);
        let image = STANDARD.decode(
            frames[0]["image_url"]
                .as_str()
                .unwrap()
                .strip_prefix("data:image/jpeg;base64,")
                .unwrap(),
        )?;
        assert!(
            image
                .windows(9)
                .any(|w| w == [255, 192, 0, 17, 8, 0, 16, 0, 24])
        );
        let wav = STANDARD.decode(
            output["audio"]["audio_url"]
                .as_str()
                .unwrap()
                .strip_prefix("data:audio/wav;base64,")
                .unwrap(),
        )?;
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav.len(), 32044);
        Ok(())
    }
}
