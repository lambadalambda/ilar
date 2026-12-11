//! OpenAI Responses API provider.

use std::collections::HashMap;

use anyhow::Context as _;

use super::event::{ProviderEvent, StopReason};
use super::mapper::{MapperCore, MapperLabels, required_str, wire_usage};
use super::request::{Request, ToolDefinition, merge_options, resolve_model};
use super::transport::{self, Affinity, EventMapper as TransportEventMapper, TransportResponse};
use super::{EventStream, Provider};
use crate::session::{ChatMessage, ContentBlock, Role};

#[derive(Clone)]
enum Auth {
    ApiKey(String),
    /// ChatGPT OAuth (Codex-style): bearer from the token store, one
    /// refresh-and-retry on 401.
    ChatGpt {
        store: crate::auth::AuthStore,
    },
}

#[derive(Clone)]
pub struct OpenAIProvider {
    auth: Auth,
    /// Prefix an ilar model id must carry to be served here: `openai`
    /// for the API and ChatGPT backends, the gateway's own name when a
    /// third party fronts the Responses wire (see [`super::opencode`]).
    prefix: &'static str,
    base_url: String,
    prompt_cache_key: bool,
    /// The backend keeps no response state (`store: false`), so reasoning
    /// is asked for encrypted and replayed from the session.
    stateless: bool,
    affinity: Affinity,
    token_url: String,
    http: reqwest::Client,
}

impl OpenAIProvider {
    /// `base_url` overrides the default `https://api.openai.com/v1`
    /// (proxies, gateways).
    pub fn new(api_key: String, base_url: Option<String>) -> Self {
        let prompt_cache_key = base_url.is_none();
        Self {
            auth: Auth::ApiKey(api_key),
            prefix: "openai",
            base_url: base_url.unwrap_or_else(|| "https://api.openai.com/v1".into()),
            prompt_cache_key,
            stateless: false,
            // Codex-backend headers; the public API has no use for them.
            affinity: Affinity::None,
            token_url: format!("{}/oauth/token", crate::auth::AUTH_BASE),
            http: transport::streaming_client(),
        }
    }

    /// ChatGPT-account auth: Responses API through the ChatGPT backend.
    pub fn with_chatgpt_auth(store: crate::auth::AuthStore, base_url: Option<String>) -> Self {
        let prompt_cache_key = base_url.is_none();
        Self {
            auth: Auth::ChatGpt { store },
            prefix: "openai",
            base_url: base_url.unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".into()),
            prompt_cache_key,
            // The ChatGPT backend rejects server-side state retention.
            stateless: true,
            affinity: if prompt_cache_key {
                Affinity::Codex
            } else {
                Affinity::None
            },
            token_url: format!("{}/oauth/token", crate::auth::AUTH_BASE),
            http: transport::streaming_client(),
        }
    }

    /// Serve ids under another provider's prefix: the same wire behind a
    /// gateway that names its models `<prefix>/<id>`.
    pub fn with_prefix(mut self, prefix: &'static str) -> Self {
        self.prefix = prefix;
        self
    }

    /// Send `store: false` on every request, for a backend that keeps
    /// no response state (see [`super::openrouter`]).
    pub fn stateless(mut self) -> Self {
        self.stateless = true;
        self
    }

    /// Test hook: point the refresh endpoint at a mock server.
    pub fn with_token_url_for_test(mut self, url: impl Into<String>) -> Self {
        self.token_url = url.into();
        self
    }

    /// Test hook: the unkeyed control arm of the live cache probe, now
    /// that sending the key is what production does.
    pub fn without_prompt_cache_key_for_test(mut self) -> Self {
        self.prompt_cache_key = false;
        self
    }

    /// The headers a gateway keys the conversation on (see [`Affinity`]).
    pub(super) fn with_affinity(mut self, affinity: Affinity) -> Self {
        self.affinity = affinity;
        self
    }

    /// The conversation's identity as headers, per this backend's policy.
    fn session_headers(&self, cache_key: Option<&str>) -> Vec<(&'static str, String)> {
        self.affinity.headers(cache_key)
    }

    /// Test hook: the control arm for the session-affinity headers.
    pub fn without_session_headers_for_test(mut self) -> Self {
        self.affinity = Affinity::None;
        self
    }

    fn wire_body(&self, req: &Request) -> anyhow::Result<serde_json::Value> {
        let model = crate::model::find(&req.model);
        let reasoning_summaries = model.is_some_and(|model| model.reasoning_summaries);
        let message_phase = model.is_some_and(|model| model.message_phase);
        let (provider, model_id) = resolve_model(&req.model)?;
        if provider != self.prefix {
            anyhow::bail!(
                "model provider mismatch: expected {}, got {provider}",
                self.prefix
            );
        }
        let input = req
            .messages
            .iter()
            .flat_map(|msg| wire_input_items(msg, message_phase))
            .collect::<Vec<_>>();
        let mut body = serde_json::Map::new();
        body.insert("model".into(), serde_json::json!(model_id));
        // Patched here, where every request to the model passes — turn,
        // aside, topic, summary — so they all keep one cached prefix.
        // Not a request without tools (the recall selector): the patch
        // is about the calls an update leads into.
        let patch = crate::model::prompt_patch(&req.model).filter(|_| !req.tools.is_empty());
        let instructions = match (req.system_prompt.as_deref(), patch) {
            (Some(prompt), Some(patch)) => Some(format!("{prompt}\n\n{patch}")),
            (None, Some(patch)) => Some(patch.to_string()),
            (prompt, None) => prompt.map(str::to_string),
        };
        body.insert("instructions".into(), serde_json::json!(instructions));
        body.insert("input".into(), serde_json::json!(input));
        body.insert(
            "tools".into(),
            serde_json::json!(req.tools.iter().map(wire_tool).collect::<Vec<_>>()),
        );
        if self.prompt_cache_key
            && let Some(cache_key) = &req.cache_key
        {
            body.insert("prompt_cache_key".into(), serde_json::json!(cache_key));
        }
        body.insert("stream".into(), serde_json::json!(true));
        merge_options(
            &mut body,
            &req.options,
            &[
                "model",
                "instructions",
                "input",
                "tools",
                "prompt_cache_key",
                "stream",
            ],
        )?;
        // The Codex backend behind a ChatGPT login refuses an output
        // cap outright ("unsupported parameter"); the public API takes
        // it. The loop's cap is dropped here rather than never sent,
        // so the API keeps it.
        if matches!(self.auth, Auth::ChatGpt { .. }) {
            body.remove("max_output_tokens");
        }
        if reasoning_summaries {
            let reasoning = body
                .entry("reasoning")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(reasoning) = reasoning.as_object_mut() {
                reasoning
                    .entry("summary")
                    .or_insert_with(|| serde_json::json!("auto"));
            }
        }
        Ok(serde_json::Value::Object(body))
    }
}

/// One neutral message may map to zero (dropped thinking) or more wire items.
///
/// Items go back in the canonical shape the API returned them in, because
/// a replayed conversation is only cacheable if the server can rebuild the
/// same item graph: typed `message` items rather than bare role/content
/// pairs, and function calls carrying the item id a preceding reasoning
/// item refers to. A text-only `function_call_output.output` stays a plain
/// string — that is the canonical form for text results, arrays being for
/// multimodal ones.
fn wire_input_items(msg: &ChatMessage, message_phase: bool) -> Vec<serde_json::Value> {
    let mut items = Vec::new();
    // Text and images gather as parts of one message item; consecutive
    // text merges into a single part so a text-only message keeps the
    // exact wire shape it always had (cached prefixes must not move).
    let (role, text_part) = match msg.role {
        Role::User => ("user", "input_text"),
        Role::Assistant => ("assistant", "output_text"),
    };
    let mut parts: Vec<serde_json::Value> = Vec::new();
    let push_text = |parts: &mut Vec<serde_json::Value>, t: &str| match parts.last_mut() {
        _ if t.is_empty() => {}
        // Two blocks are two things said. A merged pair of user events
        // — a task notification and the prompt after it — must not
        // arrive as one word, so the merge is a paragraph break rather
        // than a concatenation.
        Some(last) if last["type"] == text_part => {
            // Never empty: the only arm that creates a text part
            // refuses an empty run, and the guard above refuses one
            // here, so this is always two runs to join.
            let previous = last["text"].as_str().unwrap_or_default();
            last["text"] = serde_json::json!(format!("{previous}\n\n{t}"));
        }
        _ => parts.push(serde_json::json!({"type": text_part, "text": t})),
    };
    // A model that tags its lead-ins gets the tag back: as the wire
    // gave it when the log kept it, else derived — text beside a call
    // is commentary. Sent back bare, a lead-in reads as a final answer,
    // and the model learns to announce a call and stop.
    let derived = (matches!(msg.role, Role::Assistant)
        && msg
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall { .. })))
    .then_some(crate::session::TextPhase::Commentary);
    let flush_parts = |parts: &mut Vec<serde_json::Value>,
                       items: &mut Vec<serde_json::Value>,
                       stored: Option<crate::session::TextPhase>| {
        if !parts.is_empty() {
            let mut message = serde_json::json!({
                "type": "message",
                "role": role,
                "content": std::mem::take(parts),
            });
            if let Some(phase) = message_phase.then(|| stored.or(derived)).flatten() {
                message["phase"] = serde_json::json!(phase);
            }
            items.push(message);
        }
    };
    // The phase of the text gathered so far: text the wire sent as two
    // phases goes back as two items, never one.
    let mut run_phase = None;
    for block in &msg.content {
        match block {
            ContentBlock::Text { text: t, phase } => {
                if *phase != run_phase {
                    flush_parts(&mut parts, &mut items, run_phase);
                    run_phase = *phase;
                }
                push_text(&mut parts, t);
            }
            ContentBlock::Image { image } => parts.push(serde_json::json!({
                "type": "input_image",
                "image_url": image.data_url(),
            })),
            ContentBlock::Thinking { .. } => {} // reasoning items are server-managed
            ContentBlock::ReasoningSummary { .. } => {}
            ContentBlock::Diagnostic { .. } => {}
            ContentBlock::Reasoning { item } => {
                // Other native wires' replay state is not a Responses item.
                if !super::gemini::is_replay_item(item) && !super::anthropic::is_replay_item(item) {
                    flush_parts(&mut parts, &mut items, run_phase);
                    items.push(item.clone());
                }
            }
            ContentBlock::ToolCall {
                id,
                name,
                input,
                item_id,
            } => {
                flush_parts(&mut parts, &mut items, run_phase);
                let input = input
                    .is_object()
                    .then_some(input)
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                let mut call = serde_json::json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                });
                // Omitted for sessions recorded before the id was kept,
                // and for calls that never had one.
                if let Some(item_id) = item_id
                    && let Some(object) = call.as_object_mut()
                {
                    object.insert("id".into(), serde_json::json!(item_id));
                }
                items.push(call);
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                images,
                ..
            } => {
                flush_parts(&mut parts, &mut items, run_phase);
                // Text first, then the images, as parts of the one output
                // the call is waiting for. Every OpenAI model on the
                // catalog sees, so nothing is gated away here.
                let output = if images.is_empty() {
                    serde_json::json!(content)
                } else {
                    let mut output =
                        vec![serde_json::json!({"type": "input_text", "text": content})];
                    output.extend(images.iter().map(|image| {
                        serde_json::json!({
                            "type": "input_image",
                            "image_url": image.data_url(),
                        })
                    }));
                    serde_json::json!(output)
                };
                items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id,
                    "output": output,
                }));
            }
        }
    }
    flush_parts(&mut parts, &mut items, run_phase);
    items
}

fn wire_tool(tool: &ToolDefinition) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema,
        // Responses otherwise normalizes compatible schemas into strict mode,
        // which can turn optional arguments into required filler values.
        "strict": false,
    })
}

impl Provider for OpenAIProvider {
    fn provider_prefix(&self) -> Option<&'static str> {
        Some(self.prefix)
    }

    fn stream(&self, req: Request) -> anyhow::Result<EventStream> {
        self.stream_with_media(req, &super::media::TurnMedia::default())
    }

    fn stream_with_media(
        &self,
        req: Request,
        media: &super::media::TurnMedia,
    ) -> anyhow::Result<EventStream> {
        let mut body = self.wire_body(&req)?;
        let is_chatgpt = matches!(self.auth, Auth::ChatGpt { .. });
        if super::media::supported(&req.model) {
            media.apply(&mut body, is_chatgpt);
        }
        if self.stateless
            && let Some(object) = body.as_object_mut()
        {
            object.insert("store".into(), serde_json::json!(false));
        }
        if let Some(object) = body.as_object_mut()
            && object.get("store") == Some(&serde_json::Value::Bool(false))
        {
            let include = object
                .entry("include")
                .or_insert_with(|| serde_json::json!([]));
            if let Some(include) = include.as_array_mut()
                && !include
                    .iter()
                    .any(|item| item == "reasoning.encrypted_content")
            {
                include.push(serde_json::json!("reasoning.encrypted_content"));
            }
        }

        let session_headers = self.session_headers(req.cache_key.as_deref());
        let url = format!("{}/responses", self.base_url);
        let (token, account, auth_store) = match &self.auth {
            Auth::ApiKey(key) => (key.clone(), None, None),
            Auth::ChatGpt { store } => {
                let tokens = store
                    .load()
                    .context("OpenAI ChatGPT auth store")?
                    .ok_or_else(|| {
                        anyhow::anyhow!("OpenAI ChatGPT auth: not logged in — run `ilar login`")
                    })?;
                (tokens.access_token, tokens.account_id, Some(store.clone()))
            }
        };

        let http = self.http.clone();
        let token_url = self.token_url.clone();
        let provider = self.prefix;
        let send = async move {
            let mut current_token = token;
            let mut current_account = account;
            let mut refreshed = false;

            loop {
                let mut builder = http.post(&url).bearer_auth(&current_token).json(&body);
                if is_chatgpt {
                    builder = builder
                        .header("originator", "codex_cli_rs")
                        .header("OpenAI-Beta", "responses=experimental");
                    if let Some(account) = &current_account {
                        builder = builder.header("chatgpt-account-id", account);
                    }
                }
                for (name, value) in &session_headers {
                    builder = builder.header(*name, value);
                }
                let request = builder.build().map_err(transport::fatal)?;
                match http
                    .execute(request)
                    .await
                    .map_err(transport::request_error)
                {
                    Ok(response) => {
                        if response.status() == reqwest::StatusCode::UNAUTHORIZED
                            && is_chatgpt
                            && !refreshed
                            && let Some(store) = &auth_store
                        {
                            refreshed = true;
                            match crate::auth::refresh_tokens(
                                store,
                                &current_token,
                                &token_url,
                                &http,
                            )
                            .await
                            {
                                Ok(tokens) => {
                                    current_token = tokens.access_token;
                                    if tokens.account_id.is_some() {
                                        current_account = tokens.account_id;
                                    }
                                    continue;
                                }
                                Err(e) => {
                                    return Err(transport::fatal(format!(
                                        "token refresh failed: {e:#}"
                                    )));
                                }
                            }
                        }
                        return Ok(TransportResponse {
                            response,
                            secrets: vec![current_token],
                            provider,
                            credential: if is_chatgpt {
                                transport::Credential::OAuth
                            } else {
                                transport::Credential::ApiKey
                            },
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(transport::stream(send, EventMapper::default()))
    }
}

/// Maps Responses API data payloads to neutral events.
struct EventMapper {
    /// Terminal state and the tool-call ledger, keyed by item_id (fc_...):
    /// deltas carry item_id, neutral tool events carry call_id.
    core: MapperCore,
    completed_inputs: HashMap<String, serde_json::Value>,
    completed_items: std::collections::HashSet<String>,
    refusal_seen: bool,
    reasoning_items: HashMap<String, u64>,
    reasoning_summary: Option<ActiveReasoningSummary>,
    started_summaries: std::collections::HashSet<ReasoningSummaryKey>,
    closed_summaries: HashMap<ReasoningSummaryKey, ClosedReasoningSummary>,
}

impl Default for EventMapper {
    fn default() -> Self {
        Self {
            core: MapperCore::new(MapperLabels {
                flavor: "OpenAI",
                terminal: "terminal completion",
                expected: "completion",
            }),
            completed_inputs: HashMap::new(),
            completed_items: std::collections::HashSet::new(),
            refusal_seen: false,
            reasoning_items: HashMap::new(),
            reasoning_summary: None,
            started_summaries: std::collections::HashSet::new(),
            closed_summaries: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ReasoningSummaryKey {
    item_id: String,
    output_index: u64,
    summary_index: u64,
}

struct ActiveReasoningSummary {
    key: ReasoningSummaryKey,
    text: String,
    text_done: bool,
}

#[derive(Clone)]
struct ClosedReasoningSummary {
    text: String,
    complete: bool,
}

impl TransportEventMapper for EventMapper {
    fn map(&mut self, data: &str) -> Result<Vec<ProviderEvent>, String> {
        self.core.guard_open()?;
        let value = serde_json::from_str::<serde_json::Value>(data)
            .map_err(|error| format!("invalid OpenAI event JSON: {error}"))?;
        let kind = required_str(&value, "type", "OpenAI event type")?;
        let events = match kind {
            "response.output_text.delta" => {
                vec![ProviderEvent::TextDelta(
                    required_str(&value, "delta", "OpenAI text delta")?.into(),
                )]
            }
            "response.refusal.delta" => {
                // Surface refusal text as deltas so it isn't lost; the
                // stop reason marks the turn as refused.
                self.refusal_seen = true;
                vec![ProviderEvent::TextDelta(
                    required_str(&value, "delta", "OpenAI refusal delta")?.into(),
                )]
            }
            "response.reasoning_summary_part.added" => {
                let key = reasoning_summary_key(&value)?;
                if !self.started_summaries.insert(key.clone())
                    || self.closed_summaries.contains_key(&key)
                {
                    return Err("duplicate OpenAI reasoning summary part".into());
                }
                if self.reasoning_items.get(&key.item_id) != Some(&key.output_index) {
                    return Err("OpenAI reasoning summary referenced an unannounced item".into());
                }
                if self.reasoning_summary.is_some() {
                    return Err("OpenAI reasoning summaries overlapped".into());
                }
                let text = reasoning_summary_part_text(&value)?;
                self.reasoning_summary = Some(ActiveReasoningSummary {
                    key,
                    text: text.into(),
                    text_done: false,
                });
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![ProviderEvent::ReasoningSummaryDelta(text.into())]
                }
            }
            "response.reasoning_summary_text.delta" => {
                let key = reasoning_summary_key(&value)?;
                if !self.started_summaries.contains(&key)
                    || self.closed_summaries.contains_key(&key)
                {
                    return Err("OpenAI reasoning summary delta arrived outside its part".into());
                }
                let delta = required_string(&value, "delta", "OpenAI reasoning summary delta")?;
                let Some(summary) = self
                    .reasoning_summary
                    .as_mut()
                    .filter(|summary| summary.key == key)
                else {
                    return Err("OpenAI reasoning summary delta referenced the wrong part".into());
                };
                if summary.text_done {
                    return Err(
                        "OpenAI reasoning summary delta arrived after text completion".into(),
                    );
                }
                summary.text.push_str(delta);
                if delta.is_empty() {
                    Vec::new()
                } else {
                    vec![ProviderEvent::ReasoningSummaryDelta(delta.into())]
                }
            }
            "response.reasoning_summary_text.done" => {
                let key = reasoning_summary_key(&value)?;
                if !self.started_summaries.contains(&key)
                    || self.closed_summaries.contains_key(&key)
                {
                    return Err("OpenAI reasoning summary text completed outside its part".into());
                }
                let text = required_string(&value, "text", "OpenAI reasoning summary text")?;
                let Some(summary) = self
                    .reasoning_summary
                    .as_mut()
                    .filter(|summary| summary.key == key)
                else {
                    return Err("OpenAI reasoning summary text referenced the wrong part".into());
                };
                if summary.text_done {
                    return Err("duplicate OpenAI reasoning summary text completion".into());
                }
                let mut events = Vec::new();
                if summary.text.is_empty() && !text.is_empty() {
                    summary.text.push_str(text);
                    events.push(ProviderEvent::ReasoningSummaryDelta(text.into()));
                } else if summary.text != text {
                    return Err("OpenAI reasoning summary changed at completion".into());
                }
                summary.text_done = true;
                events
            }
            "response.reasoning_summary_part.done" => {
                let key = reasoning_summary_key(&value)?;
                if !self.started_summaries.contains(&key)
                    || self.closed_summaries.contains_key(&key)
                {
                    return Err("duplicate OpenAI reasoning summary part completion".into());
                }
                let text = reasoning_summary_part_text(&value)?;
                let Some(mut summary) = self
                    .reasoning_summary
                    .take()
                    .filter(|summary| summary.key == key)
                else {
                    return Err("OpenAI reasoning summary part completion mismatch".into());
                };
                let mut events = Vec::new();
                if summary.text.is_empty() && !text.is_empty() {
                    summary.text.push_str(text);
                    events.push(ProviderEvent::ReasoningSummaryDelta(text.into()));
                } else if summary.text != text {
                    return Err("OpenAI reasoning summary part changed at completion".into());
                }
                let status = value
                    .get("status")
                    .map(|status| {
                        status
                            .as_str()
                            .ok_or_else(|| "invalid OpenAI reasoning summary status".to_string())
                    })
                    .transpose()?;
                let complete = match status {
                    None if summary.text_done => {
                        events.push(ProviderEvent::ReasoningSummaryCompleted);
                        true
                    }
                    None => {
                        return Err(
                            "OpenAI reasoning summary part completed before its text".into()
                        );
                    }
                    Some("incomplete") => false,
                    Some(status) => {
                        return Err(format!(
                            "unsupported OpenAI reasoning summary status {status:?}"
                        ));
                    }
                };
                self.closed_summaries.insert(
                    key,
                    ClosedReasoningSummary {
                        text: summary.text,
                        complete,
                    },
                );
                events
            }
            "response.output_item.added" => {
                let item = value
                    .get("item")
                    .filter(|item| item.is_object())
                    .ok_or_else(|| "missing OpenAI output item".to_string())?;
                let item_type = required_str(item, "type", "OpenAI output item type")?;
                if item_type == "function_call" {
                    let call_id = required_str(item, "call_id", "OpenAI tool call id")?.to_string();
                    let name = required_str(item, "name", "OpenAI tool name")?.to_string();
                    let item_id = required_str(item, "id", "OpenAI tool item id")?.to_string();
                    if self.core.has_key(&item_id) || self.core.has_id(&call_id) {
                        return Err(format!("duplicate OpenAI tool call id {call_id:?}"));
                    }
                    // Responses announces calls in wire order.
                    let order = self.core.len();
                    self.core
                        .start(item_id.clone(), order, call_id.clone(), name.clone());
                    vec![ProviderEvent::ToolCallStarted {
                        id: call_id,
                        name,
                        item_id: Some(item_id),
                    }]
                } else if item_type == "reasoning" {
                    let item_id = required_str(item, "id", "OpenAI reasoning item id")?;
                    let output_index =
                        required_u64(&value, "output_index", "OpenAI reasoning output index")?;
                    if self
                        .reasoning_items
                        .insert(item_id.into(), output_index)
                        .is_some()
                    {
                        return Err(format!("duplicate OpenAI reasoning item {item_id:?}"));
                    }
                    Vec::new()
                } else if item_type == "message" {
                    // A phase this build does not know is dropped, not
                    // guessed: the message replays as it did before.
                    item.get("phase")
                        .and_then(|phase| serde_json::from_value(phase.clone()).ok())
                        .map(ProviderEvent::TextPhase)
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                }
            }
            "response.output_item.done" => {
                let item = value
                    .get("item")
                    .filter(|item| item.is_object())
                    .ok_or_else(|| "missing OpenAI completed output item".to_string())?;
                let item_type = required_str(item, "type", "OpenAI completed item type")?;
                if matches!(item_type, "video_metadata_call" | "video_read_call") {
                    let id = required_str(item, "call_id", "video call id")?.to_owned();
                    let key = required_str(item, "id", "video item id")?.to_owned();
                    if self.core.has_key(&key)
                        || self.core.has_id(&id)
                        || item["execution"] != "client"
                        || (item_type == "video_read_call" && item["status"] != "completed")
                    {
                        return Err("invalid or duplicate OpenAI video call".into());
                    }
                    let name = super::media::VIDEO_TOOL.to_owned();
                    self.core
                        .start(key.clone(), self.core.len(), id.clone(), name.clone());
                    self.core.complete_call(&key);
                    vec![
                        ProviderEvent::ToolCallStarted {
                            id: id.clone(),
                            name: name.clone(),
                            item_id: Some(key),
                        },
                        ProviderEvent::ToolCallCompleted {
                            id,
                            name,
                            input: item.clone(),
                        },
                    ]
                } else if item_type == "reasoning" {
                    let item_id = required_str(item, "id", "OpenAI completed reasoning item id")?;
                    if !self.completed_items.insert(item_id.into()) {
                        return Err(format!(
                            "duplicate completed OpenAI reasoning item {item_id:?}"
                        ));
                    }
                    let output_index =
                        required_u64(&value, "output_index", "OpenAI reasoning output index")?;
                    if self.reasoning_items.remove(item_id) != Some(output_index) {
                        return Err("OpenAI completed reasoning item mismatched its start".into());
                    }
                    let summaries = item
                        .get("summary")
                        .and_then(serde_json::Value::as_array)
                        .ok_or_else(|| {
                            "missing OpenAI completed reasoning summaries".to_string()
                        })?;
                    let expected = self
                        .closed_summaries
                        .iter()
                        .filter(|(key, _)| key.item_id == item_id)
                        .map(|(key, summary)| (key.clone(), summary.clone()))
                        .collect::<Vec<_>>();
                    if summaries.len() != expected.len() {
                        return Err("OpenAI completed reasoning summaries changed count".into());
                    }
                    let item_incomplete = item.get("status").and_then(serde_json::Value::as_str)
                        == Some("incomplete");
                    for (key, expected_summary) in &expected {
                        let summary = summaries
                            .get(key.summary_index as usize)
                            .filter(|summary| summary.is_object())
                            .ok_or_else(|| {
                                "missing OpenAI completed reasoning summary".to_string()
                            })?;
                        if required_str(summary, "type", "OpenAI reasoning summary type")?
                            != "summary_text"
                            || required_string(
                                summary,
                                "text",
                                "OpenAI completed reasoning summary text",
                            )? != expected_summary.text
                        {
                            return Err("OpenAI completed reasoning summary changed content".into());
                        }
                        if !expected_summary.complete && !item_incomplete {
                            return Err(
                                "incomplete OpenAI reasoning summary closed in a completed item"
                                    .into(),
                            );
                        }
                    }
                    for (key, _) in expected {
                        self.closed_summaries.remove(&key);
                    }
                    vec![ProviderEvent::ReasoningItem { item: item.clone() }]
                } else if item_type == "function_call" {
                    let item_id = required_str(item, "id", "OpenAI completed tool item id")?;
                    if !self.completed_items.insert(item_id.into()) {
                        return Err(format!("duplicate completed OpenAI tool item {item_id:?}"));
                    }
                    let call_id = required_str(item, "call_id", "OpenAI completed tool call id")?;
                    let name = required_str(item, "name", "OpenAI completed tool name")?;
                    let arguments =
                        required_str(item, "arguments", "OpenAI completed tool arguments")?;
                    let Some(started) = self.core.call(item_id) else {
                        return Err(format!(
                            "completed OpenAI item references unknown tool {item_id:?}"
                        ));
                    };
                    if started.id != call_id || started.name != name {
                        return Err(format!(
                            "completed OpenAI item {item_id:?} contradicts its start"
                        ));
                    }
                    let completed = self.completed_inputs.get(item_id).ok_or_else(|| {
                        format!("OpenAI item {item_id:?} completed before its arguments")
                    })?;
                    let item_input: serde_json::Value =
                        serde_json::from_str(arguments).map_err(|error| {
                            format!("invalid OpenAI completed item arguments: {error}")
                        })?;
                    if &item_input != completed {
                        return Err(format!(
                            "completed OpenAI item {item_id:?} changed its arguments"
                        ));
                    }
                    Vec::new()
                } else {
                    Vec::new()
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = required_str(&value, "item_id", "OpenAI argument item id")?;
                let id = self
                    .core
                    .call(item_id)
                    .map(|call| call.id.clone())
                    .ok_or_else(|| {
                        format!("arguments reference unknown OpenAI item {item_id:?}")
                    })?;
                if !self.core.is_pending(item_id) {
                    return Err(format!(
                        "arguments arrived after completion for OpenAI tool call {id:?}"
                    ));
                }
                vec![ProviderEvent::ToolCallInputDelta {
                    id,
                    delta: required_str(&value, "delta", "OpenAI argument delta")?.into(),
                }]
            }
            "response.function_call_arguments.done" => {
                let item_id = required_str(&value, "item_id", "OpenAI argument item id")?;
                let id = self
                    .core
                    .call(item_id)
                    .map(|call| call.id.clone())
                    .ok_or_else(|| {
                        format!("arguments reference unknown OpenAI item {item_id:?}")
                    })?;
                if !self.core.is_pending(item_id) {
                    return Err(format!("duplicate completion for OpenAI tool call {id:?}"));
                }
                let (id, name) = self.core.complete_call(item_id).expect("pending call");
                let args = required_str(&value, "arguments", "OpenAI completed arguments")?;
                let input = self.core.parse_tool_input(args)?;
                self.completed_inputs.insert(item_id.into(), input.clone());
                // Function calls cannot request native video operations.
                let input = if name == super::media::VIDEO_TOOL
                    && (!matches!(input["operation"].as_str(), Some("metadata" | "frames"))
                        || input.get("execution").is_some())
                {
                    serde_json::Value::Null
                } else {
                    input
                };
                vec![ProviderEvent::ToolCallCompleted { id, name, input }]
            }
            "response.completed" | "response.incomplete" => {
                if self.reasoning_summary.is_some()
                    || !self.reasoning_items.is_empty()
                    || !self.closed_summaries.is_empty()
                {
                    return Err("OpenAI response completed with unfinished reasoning state".into());
                }
                let response = value
                    .get("response")
                    .and_then(serde_json::Value::as_object)
                    .ok_or_else(|| "missing OpenAI response object".to_string())?;
                if kind == "response.completed" && !self.core.all_complete() {
                    return Err("OpenAI response completed with unfinished tool calls".into());
                }
                self.core.complete();
                let mut events = Vec::new();
                let mut truncated = false;
                if kind == "response.incomplete" {
                    let reason = response
                        .get("incomplete_details")
                        .and_then(|details| details.get("reason"))
                        .and_then(serde_json::Value::as_str)
                        .ok_or_else(|| "missing OpenAI incomplete reason".to_string())?;
                    if reason != "max_output_tokens" {
                        return Err(format!("unsupported OpenAI incomplete reason {reason:?}"));
                    }
                    truncated = true;
                    events.extend(self.core.truncated_completions());
                }
                let stop_reason = if truncated {
                    StopReason::MaxTokens
                } else if self.refusal_seen {
                    StopReason::Refusal
                } else if !self.core.is_empty() {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                self.core.validate_stop(&stop_reason, self.refusal_seen)?;
                events.push(ProviderEvent::TurnComplete {
                    stop_reason,
                    usage: wire_usage(response.get("usage").unwrap_or(&serde_json::Value::Null)),
                });
                events
            }
            "response.failed" | "error" => {
                self.core.complete(); // terminal: don't synthesize a second error
                vec![super::error_body::stream_error_event(&value)]
            }
            _ => Vec::new(),
        };
        Ok(events)
    }

    fn finish(&mut self) -> Option<ProviderEvent> {
        self.core.finish()
    }
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    key: &str,
    label: &str,
) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("missing or invalid {label}"))
}

fn reasoning_summary_key(value: &serde_json::Value) -> Result<ReasoningSummaryKey, String> {
    Ok(ReasoningSummaryKey {
        item_id: required_str(value, "item_id", "OpenAI reasoning item id")?.into(),
        output_index: required_u64(value, "output_index", "OpenAI reasoning output index")?,
        summary_index: required_u64(value, "summary_index", "OpenAI reasoning summary index")?,
    })
}

fn reasoning_summary_part_text(value: &serde_json::Value) -> Result<&str, String> {
    let part = value
        .get("part")
        .filter(|part| part.is_object())
        .ok_or_else(|| "missing OpenAI reasoning summary part".to_string())?;
    if required_str(part, "type", "OpenAI reasoning summary part type")? != "summary_text" {
        return Err("unsupported OpenAI reasoning summary part type".into());
    }
    required_string(part, "text", "OpenAI reasoning summary part text")
}

fn required_u64(value: &serde_json::Value, field: &str, label: &str) -> Result<u64, String> {
    value
        .get(field)
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("missing or invalid {label}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_call_keeps_the_native_item_and_requests_another_step() {
        use serde_json::json;
        let mut mapper = EventMapper::default();
        let item = json!({"type":"video_read_call","id":"vrc_1","call_id":"call_1","execution":"client","status":"completed","video_id":"movie","compression":0.05});
        let events = mapper
            .map(&json!({"type":"response.output_item.done","item":item}).to_string())
            .unwrap();
        assert!(matches!(&events[1],ProviderEvent::ToolCallCompleted {input,..} if input==&item));
        let end = mapper
            .map(r#"{"type":"response.completed","response":{}}"#)
            .unwrap();
        assert_eq!(end[0].stop_reason(), Some(StopReason::ToolUse));
    }

    #[test]
    fn tool_wire_explicitly_preserves_optional_arguments() {
        let tool = crate::tools::ToolRegistry::builtin()
            .with_sandbox_extensions(true)
            .definitions()
            .into_iter()
            .find(|tool| tool.name == "grep")
            .unwrap();
        let wire = wire_tool(&tool);
        assert_eq!(wire["strict"], false);
        assert_eq!(wire["parameters"], tool.input_schema);
        assert!(
            !wire["parameters"]["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("sandbox"))
        );
    }

    /// A replayed conversation is only cacheable if the server can
    /// rebuild the item graph it handed us, so items go back in the shape
    /// they came in: typed `message` items, and function calls carrying
    /// the item id that a preceding reasoning item refers to. Sending
    /// bare `{role, content}` pairs and anonymous calls left the backend
    /// synthesizing identity per request, and cache reads collapsed as
    /// soon as a step appended more than a couple of calls.
    /// Two user events in a row merge into one message with two text
    /// blocks. Concatenated bare they reach the model as
    /// `…</task-notification>fix the bug`. One part, two paragraphs.
    #[test]
    fn adjacent_text_blocks_reach_the_model_as_paragraphs() {
        let items = wire_input_items(
            &ChatMessage {
                role: Role::User,
                content: vec![
                    ContentBlock::text("<task-notification>the build is green</task-notification>"),
                    ContentBlock::text(String::new()),
                    ContentBlock::text("fix the bug"),
                ],
            },
            false,
        );
        assert_eq!(items.len(), 1);
        let content = items[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "still one part: {content:?}");
        assert_eq!(
            content[0]["text"],
            "<task-notification>the build is green</task-notification>\n\nfix the bug"
        );
    }

    #[test]
    fn replayed_items_keep_the_shape_and_identity_the_api_gave_them() {
        let message = wire_input_items(
            &ChatMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::text("on it"),
                    ContentBlock::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        input: serde_json::json!({"path": "Cargo.toml"}),
                        item_id: Some("fc_1".into()),
                    },
                ],
            },
            false,
        );

        assert_eq!(message[0]["type"], "message");
        assert_eq!(message[0]["role"], "assistant");
        // Assistant text is `output_text`; user text is `input_text`.
        assert_eq!(message[0]["content"][0]["type"], "output_text");
        assert_eq!(message[0]["content"][0]["text"], "on it");
        assert_eq!(message[1]["type"], "function_call");
        assert_eq!(message[1]["id"], "fc_1");
        assert_eq!(message[1]["call_id"], "call_1");

        let user = wire_input_items(&ChatMessage::user_text("hello"), false);
        assert_eq!(user[0]["content"][0]["type"], "input_text");

        // A session recorded before item ids were captured still replays;
        // it simply has no id to send.
        let legacy = wire_input_items(
            &ChatMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "call_2".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                    item_id: None,
                }],
            },
            false,
        );
        assert!(legacy[0].get("id").is_none(), "{:?}", legacy[0]);
    }

    /// Text and images travel as parts of ONE message item, text first
    /// — two items would give the model two user turns for one message.
    #[test]
    fn a_user_image_rides_the_same_message_item_as_its_text() {
        let items = wire_input_items(
            &ChatMessage {
                role: Role::User,
                content: vec![
                    ContentBlock::text("what is this?"),
                    ContentBlock::Image {
                        image: crate::session::ImageContent {
                            media_type: "image/png".into(),
                            data: "aGVsbG8=".into(),
                        },
                    },
                ],
            },
            false,
        );

        assert_eq!(items.len(), 1, "{items:?}");
        let content = items[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "what is this?");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/png;base64,aGVsbG8=");
    }

    /// The call id pairs a call with its result; the item id names the
    /// call itself. Conflating them would break tool results.
    #[test]
    fn a_tool_result_still_references_the_call_id() {
        let items = wire_input_items(
            &ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "ok".into(),
                    is_error: false,
                    images: Vec::new(),
                }],
            },
            false,
        );
        assert_eq!(items[0]["type"], "function_call_output");
        assert_eq!(items[0]["call_id"], "call_1");
        // Text output is a plain string; arrays are the multimodal form.
        assert_eq!(items[0]["output"], "ok");
    }

    /// `prompt_cache_key` influences routing but does not pin it. The
    /// Codex backend takes the conversation's identity from headers, and
    /// without them a request lands wherever — measured at 2/10 follow-up
    /// steps reading a cache, against 10/10 with them.
    #[test]
    fn the_codex_backend_never_sees_an_output_cap_and_the_api_does() {
        let mut request = Request::with_model("openai/gpt-5.6-sol");
        request.messages = vec![ChatMessage::user_text("hi")];
        request.options = serde_json::json!({"max_output_tokens": 32768});
        let chatgpt = OpenAIProvider::with_chatgpt_auth(
            crate::auth::AuthStore::open(std::path::PathBuf::from("unused")),
            None,
        );
        let body = chatgpt.wire_body(&request).unwrap();
        assert!(body.get("max_output_tokens").is_none(), "{body}");
        let api_key = OpenAIProvider::new("test".into(), None);
        let body = api_key.wire_body(&request).unwrap();
        assert_eq!(body["max_output_tokens"], 32768, "{body}");
    }

    #[test]
    fn the_codex_backend_gets_the_conversation_identity_as_headers() {
        let chatgpt = OpenAIProvider::with_chatgpt_auth(
            crate::auth::AuthStore::open(std::path::PathBuf::from("unused")),
            None,
        );
        assert_eq!(
            chatgpt.session_headers(Some("session-123")),
            vec![
                ("session-id", "session-123".to_string()),
                ("thread-id", "session-123".to_string()),
            ]
        );
        // Nothing to pin to.
        assert!(chatgpt.session_headers(None).is_empty());

        // The public API has no use for them, and a gateway may reject
        // headers it does not know — same rule as `prompt_cache_key`.
        let api_key = OpenAIProvider::new("test".into(), None);
        assert!(api_key.session_headers(Some("session-123")).is_empty());
        let gateway = OpenAIProvider::with_chatgpt_auth(
            crate::auth::AuthStore::open(std::path::PathBuf::from("unused")),
            Some("https://gateway.example/codex".into()),
        );
        assert!(gateway.session_headers(Some("session-123")).is_empty());
    }

    #[test]
    fn cache_key_is_mapped_to_openai_prompt_cache_key() {
        let provider = OpenAIProvider::new("test".into(), None);
        let mut request = Request::with_model("openai/gpt-5.2");
        request.cache_key = Some("session-123".into());

        let body = provider.wire_body(&request).unwrap();

        assert_eq!(body["prompt_cache_key"], "session-123");
    }

    /// The Codex backend accepts the field — a live probe established that
    /// much — and it is the only session-affinity lever the API offers.
    /// The probe could not measure a routing *benefit*, but a null result
    /// over two samples is not a reason to withhold it.
    #[test]
    fn chatgpt_backend_receives_the_prompt_cache_key() {
        let provider = OpenAIProvider::with_chatgpt_auth(
            crate::auth::AuthStore::open(std::path::PathBuf::from("unused")),
            None,
        );
        let mut request = Request::with_model("openai/gpt-5.2");
        request.cache_key = Some("session-123".into());

        let body = provider.wire_body(&request).unwrap();

        assert_eq!(body["prompt_cache_key"], "session-123");
    }

    /// Both auth paths follow one rule: the documented endpoint gets the
    /// field, a gateway that may reject unknown fields does not.
    #[test]
    fn a_custom_chatgpt_endpoint_omits_the_prompt_cache_key() {
        let provider = OpenAIProvider::with_chatgpt_auth(
            crate::auth::AuthStore::open(std::path::PathBuf::from("unused")),
            Some("https://gateway.example/codex".into()),
        );
        let mut request = Request::with_model("openai/gpt-5.2");
        request.cache_key = Some("session-123".into());

        let body = provider.wire_body(&request).unwrap();

        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn custom_openai_endpoint_does_not_receive_prompt_cache_key_by_default() {
        let provider =
            OpenAIProvider::new("test".into(), Some("https://gateway.example/v1".into()));
        let mut request = Request::with_model("openai/gpt-5.2");
        request.cache_key = Some("session-123".into());

        let body = provider.wire_body(&request).unwrap();

        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn consecutive_requests_keep_the_openai_prefix_byte_stable() {
        let provider = OpenAIProvider::new("test".into(), None);
        let mut first = Request::with_model("openai/gpt-5.2");
        first.system_prompt = Some("stable instructions".into());
        first.cache_key = Some("session-123".into());
        first.options = serde_json::json!({"reasoning": {"effort": "high"}});
        first.tools = vec![ToolDefinition {
            name: "read".into(),
            description: "read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        first.messages = vec![
            crate::session::ChatMessage::user_text("first"),
            crate::session::ChatMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Reasoning {
                        item: serde_json::json!({
                            "type": "reasoning",
                            "id": "rs_1",
                            "encrypted_content": "synthetic"
                        }),
                    },
                    ContentBlock::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        input: serde_json::json!({"path": "Cargo.toml"}),
                        item_id: None,
                    },
                ],
            },
            crate::session::ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "contents".into(),
                    is_error: false,
                    images: Vec::new(),
                }],
            },
        ];
        let mut second = first.clone();
        second
            .messages
            .push(crate::session::ChatMessage::user_text("second"));

        let first = provider.wire_body(&first).unwrap();
        let second = provider.wire_body(&second).unwrap();

        for key in [
            "model",
            "instructions",
            "tools",
            "reasoning",
            "prompt_cache_key",
        ] {
            assert_eq!(
                serde_json::to_vec(&first[key]).unwrap(),
                serde_json::to_vec(&second[key]).unwrap(),
                "unstable {key}"
            );
        }
        let first_input = first["input"].as_array().unwrap();
        let second_input = second["input"].as_array().unwrap();
        assert_eq!(
            serde_json::to_vec(&second_input[..first_input.len()]).unwrap(),
            serde_json::to_vec(first_input).unwrap()
        );
    }

    #[test]
    fn reasoning_summaries_are_requested_only_for_reasoning_models() {
        let supports = |id| crate::model::find(id).unwrap().reasoning_summaries;
        assert!(supports("openai/gpt-5.6-sol"));
        assert!(supports("openai/gpt-5.2"));
        assert!(supports("openai/o3"));
        assert!(!supports("openai/gpt-4o"));
    }

    /// Rows a live probe saw tag their lead-ins (2026-11-05), or their
    /// same-family twins, and Grok, which writes after the call and
    /// sends no phase.
    #[test]
    fn message_phase_is_flagged_only_where_the_wire_sends_it() {
        let uses = |id| crate::model::find(id).unwrap().message_phase;
        assert!(uses("openai/gpt-6.1-sol"));
        assert!(uses("openai/gpt-5.3-codex"));
        assert!(uses("opencode/gpt-6-astra"));
        assert!(uses("opencode/muse-spark-1.3"));
        assert!(uses("opencode-go/muse-spark-1.3-contributor"));
        assert!(!uses("opencode-go/muse-spark-1.2-contributor"));
        assert!(!uses("opencode/grok-4.7"));
        assert!(!uses("openai/gpt-5.2"));
        assert!(!uses("openai/gpt-4o"));
    }

    /// The text before a call is commentary. Untagged on replay, the
    /// model reads its own "running the tests now:" as a final answer
    /// and learns to stop there.
    #[test]
    fn a_lead_in_goes_back_as_commentary_where_the_model_tags_it() {
        let lead_in = ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::text("running the tests now:"),
                ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "cargo test"}),
                    item_id: Some("fc_1".into()),
                },
            ],
        };
        let items = wire_input_items(&lead_in, true);
        assert_eq!(items[0]["phase"], "commentary");
        assert!(items[1].get("phase").is_none(), "{:?}", items[1]);

        let untagged = wire_input_items(&lead_in, false);
        assert!(untagged[0].get("phase").is_none(), "{:?}", untagged[0]);

        let answer = ChatMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::text("all green")],
        };
        let items = wire_input_items(&answer, true);
        assert!(items[0].get("phase").is_none(), "{:?}", items[0]);

        let user = wire_input_items(&ChatMessage::user_text("go"), true);
        assert!(user[0].get("phase").is_none(), "{:?}", user[0]);
    }

    /// What the wire said wins over the guess, and only a flagged row
    /// hears either: a session moved to Grok sends no phase at all.
    #[test]
    fn a_stored_phase_goes_back_as_received() {
        let stored = |phase| ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "done, and one last look:".into(),
                    phase: Some(phase),
                },
                ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                    item_id: None,
                },
            ],
        };
        let final_answer = stored(crate::session::TextPhase::FinalAnswer);
        assert_eq!(
            wire_input_items(&final_answer, true)[0]["phase"],
            "final_answer"
        );
        assert!(
            wire_input_items(&final_answer, false)[0]
                .get("phase")
                .is_none()
        );

        let answer = ChatMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "all green".into(),
                phase: Some(crate::session::TextPhase::FinalAnswer),
            }],
        };
        assert_eq!(wire_input_items(&answer, true)[0]["phase"], "final_answer");

        // One response, two messages: each goes back as its own item.
        let both = ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "checking once more".into(),
                    phase: Some(crate::session::TextPhase::Commentary),
                },
                ContentBlock::Text {
                    text: "all green".into(),
                    phase: Some(crate::session::TextPhase::FinalAnswer),
                },
            ],
        };
        let items = wire_input_items(&both, true);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0]["phase"], "commentary");
        assert_eq!(items[1]["phase"], "final_answer");
        assert_eq!(items[1]["content"][0]["text"], "all green");
    }

    /// GPT hears how its channels work, at the end of whatever system
    /// prompt the caller sent; other rows get the prompt untouched.
    #[test]
    fn the_channel_patch_rides_only_gpt_requests() {
        let provider = OpenAIProvider::new("test".into(), None);
        let instructions = |model: &str| {
            let mut request = Request::with_model(model);
            request.system_prompt = Some("You are ilar.".into());
            request.tools = vec![ToolDefinition {
                name: "read".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }];
            provider.wire_body(&request).unwrap()["instructions"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let patch = crate::model::prompt_patch("openai/gpt-6.1-sol").expect("gpt is patched");
        // GPT briefs subagents in clipped notes "to save tokens".
        assert!(patch.contains("# Subagents") && patch.contains("full sentences"));
        assert_eq!(
            instructions("openai/gpt-6.1-sol"),
            format!("You are ilar.\n\n{patch}")
        );
        assert_eq!(instructions("openai/gpt-5.2"), "You are ilar.");

        // A request without tools — the recall selector — has no
        // tool call for an update to lead into.
        let mut toolless = Request::with_model("openai/gpt-6.1-sol");
        toolless.system_prompt = Some("Pick notes.".into());
        assert_eq!(
            provider.wire_body(&toolless).unwrap()["instructions"],
            "Pick notes."
        );

        let patched = |id| crate::model::prompt_patch(id).is_some();
        assert!(patched("opencode/gpt-6-sol"));
        assert!(patched("opencode-go/gpt-6-luna"));
        assert!(!patched("opencode-go/muse-spark-1.3-contributor"));
        assert!(!patched("opencode/grok-4.7"));
        assert!(!patched("zai/glm-5.3"));
    }

    /// Codex knows a third phase; dropped as unknown, the text would
    /// go back with a guessed one.
    #[test]
    fn a_partial_answer_is_kept_as_one() {
        let phase: crate::session::TextPhase =
            serde_json::from_value(serde_json::json!("partial_answer")).unwrap();
        let partial = ChatMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "the first half holds".into(),
                    phase: Some(phase),
                },
                ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                    item_id: None,
                },
            ],
        };
        assert_eq!(
            wire_input_items(&partial, true)[0]["phase"],
            "partial_answer"
        );
    }

    #[test]
    fn the_request_tags_lead_ins_only_for_a_flagged_row() {
        let provider = OpenAIProvider::new("test".into(), None);
        let phase_of_first_item = |model: &str| {
            let mut request = Request::with_model(model);
            request.messages = vec![ChatMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::text("checking:"),
                    ContentBlock::ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        input: serde_json::json!({}),
                        item_id: None,
                    },
                ],
            }];
            provider.wire_body(&request).unwrap()["input"][0]
                .get("phase")
                .cloned()
        };
        assert_eq!(
            phase_of_first_item("openai/gpt-6-sol"),
            Some(serde_json::json!("commentary"))
        );
        assert_eq!(phase_of_first_item("openai/gpt-5.2"), None);
    }

    #[test]
    fn explicit_reasoning_options_are_preserved() {
        let provider = OpenAIProvider::new("test".into(), None);
        let mut reasoning = Request::with_model("openai/gpt-5.2");
        reasoning.options = serde_json::json!({
            "reasoning": {"effort": "high", "summary": "detailed"}
        });
        let body = provider.wire_body(&reasoning).unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "detailed");

        let non_reasoning = provider
            .wire_body(&Request::with_model("openai/gpt-4o"))
            .unwrap();
        assert!(non_reasoning.get("reasoning").is_none());
    }
}
