//! The private chat's optional tool for editing its Delta Chat account.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use ilar::tools::{
    Tool, ToolConcurrency, ToolContext, ToolFuture, ToolOutput, WorkspaceAccess, parse_input,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::DeltaChat;

pub(super) struct ProfileTool(pub(super) Arc<DeltaChat>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    display_name: Option<String>,
    bio: Option<String>,
    avatar: Option<String>,
}

impl Tool for ProfileTool {
    fn name(&self) -> &'static str {
        super::PROFILE_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Update this Delta Chat account's shared profile. All contacts see the same profile. \
         Use only when the person asks for a profile change. Omit fields to leave them unchanged."
    }

    fn concurrency(&self) -> ToolConcurrency {
        ToolConcurrency::Barrier
    }

    fn workspace_access(&self) -> WorkspaceAccess {
        WorkspaceAccess::ReadOnly
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "display_name": {"type": "string", "description": "The name contacts see"},
                "bio": {"type": "string", "description": "Profile bio (empty to clear)"},
                "avatar": {"type": "string", "description": "Path to a PNG or JPEG in the workspace, or an empty string to remove the avatar"}
            }
        })
    }

    fn run(&self, input: Value, ctx: ToolContext) -> ToolFuture {
        let channel = self.0.clone();
        Box::pin(async move {
            if let Some(refusal) = ctx.withheld_refusal(&input) {
                return ToolOutput::error(refusal);
            }
            let update: Update = match parse_input(input, "deltachat_profile") {
                Ok(update) => update,
                Err(error) => return error,
            };
            match tokio::time::timeout(Duration::from_secs(15), apply(&channel, &ctx, update)).await
            {
                Ok(Ok(())) => ToolOutput::text("Delta Chat profile updated."),
                Ok(Err(error)) => ToolOutput::error(format!("deltachat_profile: {error:#}")),
                Err(_) => {
                    ToolOutput::error("deltachat_profile: timed out; the profile may have changed")
                }
            }
        })
    }
}

async fn apply(channel: &DeltaChat, ctx: &ToolContext, update: Update) -> Result<()> {
    ensure!(
        update.avatar.is_some() || update.display_name.is_some() || update.bio.is_some(),
        "specify at least one profile field"
    );
    let staged = match update.avatar.as_deref() {
        Some(path) if !path.is_empty() => Some(stage_avatar(ctx, path).await?),
        _ => None,
    };
    let avatar = match (&update.avatar, &staged) {
        (_, Some((_, path))) => Some(json!(
            path.to_str()
                .context("the avatar path is not valid UTF-8")?
        )),
        (Some(_), None) => Some(Value::Null),
        (None, None) => None,
    };
    let (rpc, account) = channel.connection()?;
    ensure!(account != 0, "the Delta Chat account is not ready");
    // Try the avatar first: the server can reject an invalid image.
    let mut updated = Vec::new();
    for (key, field, value) in [
        ("selfavatar", "avatar", avatar),
        (
            "displayname",
            "display name",
            update.display_name.map(Value::String),
        ),
        ("selfstatus", "bio", update.bio.map(Value::String)),
    ] {
        if let Some(value) = value {
            let result = rpc.call("set_config", json!([account, key, value])).await;
            if let Err(error) = result {
                return Err(error).with_context(|| {
                    if updated.is_empty() {
                        format!("could not set {field}")
                    } else {
                        format!(
                            "could not set {field}; already updated: {}",
                            updated.join(", ")
                        )
                    }
                });
            }
            updated.push(field);
        }
    }
    Ok(())
}

async fn stage_avatar(ctx: &ToolContext, path: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let workspace = tokio::fs::canonicalize(&ctx.cwd)
        .await
        .context("opening the workspace")?;
    let path = tokio::fs::canonicalize(workspace.join(path))
        .await
        .context("opening the avatar image")?;
    ensure!(
        path.starts_with(&workspace),
        "the avatar image must be in the workspace"
    );
    let path_text = path
        .to_str()
        .context("the avatar path is not valid UTF-8")?;
    if let Some(refusal) = ctx.withheld_refusal(&json!(path_text)) {
        anyhow::bail!(refusal);
    }
    ensure!(
        tokio::fs::metadata(&path).await?.is_file(),
        "the avatar must be an image file"
    );
    const MAX_AVATAR_BYTES: u64 = 10 * 1024 * 1024;
    let mut bytes = Vec::new();
    if ctx.sandbox.enabled {
        // Do not pass a workspace path for the unsandboxed RPC server to open.
        let mut child = ilar::sandbox::command(&workspace, &ctx.sandbox)?
            .args(["-c", "/bin/cat -- \"$1\"", "avatar", path_text])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        child
            .stdout
            .take()
            .context("opening the avatar reader")?
            .take(MAX_AVATAR_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() as u64 <= MAX_AVATAR_BYTES,
            "the avatar exceeds 10 MiB"
        );
        ensure!(
            child.wait().await?.success(),
            "the sandbox could not read the avatar image"
        );
    } else {
        tokio::fs::File::open(&path)
            .await?
            .take(MAX_AVATAR_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() as u64 <= MAX_AVATAR_BYTES,
            "the avatar exceeds 10 MiB"
        );
    }
    let name = match ilar::image::media_type(&bytes) {
        Some("image/png") => "avatar.png",
        Some("image/jpeg") => "avatar.jpg",
        _ => anyhow::bail!("the avatar must be a PNG or JPEG image"),
    };
    if let Some(refusal) = ilar::image::refusal(&bytes) {
        anyhow::bail!("{refusal}");
    }
    let staging = tempfile::tempdir()?;
    let path = staging.path().join(name);
    tokio::fs::write(&path, bytes)
        .await
        .context("staging the avatar image")?;
    Ok((staging, path))
}
