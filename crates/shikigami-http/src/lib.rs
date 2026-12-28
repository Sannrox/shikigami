//! OpenAI-compatible HTTP model adapter.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;

use shikigami_engine::config::Config;
use shikigami_engine::content::{
    ContentCapabilitiesV1, ContentDisclosureState, ContentMessageV1, ContentModelTurnV1,
    ContentPartDescriptor, ContentPartKind, MAX_CONTENT_AGGREGATE_BYTES, MAX_CONTENT_PARTS,
    ResolvedContent, ResolvedContentPart, sha256_digest, tool_arguments_part_id, validate_messages,
};
use shikigami_engine::model::{
    ChatMessage, ModelError, ModelFinishReason, ModelPort, ModelTurn, TokenUsage, ToolCall,
    effective_model_name,
};
use shikigami_engine::tools::ToolDef;

/// OpenAI-compatible chat-completions adapter for ungoverned runs.
pub struct HttpModel {
    client: Arc<reqwest::Client>,
    adapter: String,
    base_url: String,
    model: String,
    api_key: String,
    content_digest: String,
}

impl HttpModel {
    pub fn from_config(config: &Config) -> Result<Self, ModelError> {
        Self::from_config_reusing(config, None)
    }

    fn from_config_reusing(config: &Config, parent: Option<&Self>) -> Result<Self, ModelError> {
        let base_url = config
            .model
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        config
            .network
            .check_http_url(&base_url)
            .map_err(ModelError::Message)?;
        let api_key = std::env::var(&config.model.api_key_env).map_err(|_| {
            ModelError::Message(format!(
                "missing API key: set {} in the environment and start again",
                config.model.api_key_env
            ))
        })?;
        let adapter = config.model.adapter.clone();
        let model = effective_model_name(config);
        let client = match parent {
            Some(parent)
                if parent.adapter == adapter
                    && parent.base_url == base_url
                    && parent.model == model
                    && parent.api_key == api_key =>
            {
                Arc::clone(&parent.client)
            }
            _ => Arc::new(reqwest::Client::new()),
        };
        let mut digest_payload = format!("http\n{base_url}\n{model}").into_bytes();
        if let Some(path) = config.model.fallback.artifact_path.as_ref() {
            digest_payload.push(0xff);
            digest_payload.extend(std::fs::read(path)?);
        }
        Ok(Self {
            client,
            adapter,
            base_url,
            // `auto` is the governed routing default. Preserve a useful
            // direct HTTP default when users switch adapters without adding a
            // model field to their local config.
            model,
            api_key,
            content_digest: shikigami_engine::fallback::sha256_hex(&digest_payload),
        })
    }
}

fn http_err(error: reqwest::Error) -> ModelError {
    ModelError::Http(error.to_string())
}

/// Bound for the launch reachability check.
const REACHABLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Retries after the first attempt for a transient provider failure.
const MAX_RETRIES: u32 = 2;
const BASE_BACKOFF: Duration = Duration::from_millis(500);
/// Upper bound for both computed backoff and a provider's `Retry-After`.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Why one request attempt failed, and whether sending it again may succeed.
struct AttemptError {
    error: ModelError,
    transient: bool,
    retry_after: Option<Duration>,
}

impl AttemptError {
    fn permanent(error: reqwest::Error) -> Self {
        Self {
            error: http_err(error),
            transient: false,
            retry_after: None,
        }
    }

    /// Timeouts and refused connections never produced a provider answer.
    fn from_send(error: reqwest::Error) -> Self {
        let transient = error.is_timeout() || error.is_connect();
        Self {
            error: if transient {
                ModelError::Unreachable(error.to_string())
            } else {
                http_err(error)
            },
            transient,
            retry_after: None,
        }
    }

    /// 408, 429, and 5xx are the provider saying "not now"; other statuses are final.
    /// A context-window refusal is permanent so the run loop can compact and retry.
    async fn from_error_response(response: reqwest::Response) -> Self {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(|secs| Duration::from_secs(secs).min(MAX_BACKOFF));
        let body = response.text().await.unwrap_or_default();
        if context_length_refusal(status.as_u16(), &body) {
            return Self {
                error: ModelError::ContextLength,
                transient: false,
                retry_after: None,
            };
        }
        Self {
            error: ModelError::ProviderStatus {
                code: status.as_u16(),
                text: status.to_string(),
            },
            transient: status.as_u16() == 408 || status.as_u16() == 429 || status.is_server_error(),
            retry_after,
        }
    }
}

/// A malformed response body is final: observers may already have seen its text.
impl From<ModelError> for AttemptError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            transient: false,
            retry_after: None,
        }
    }
}

/// True when a non-success chat-completions response is a prompt that does
/// not fit the model window. Status is 400/413/422; the body names a
/// context-length / prompt-too-long refusal, not an output `max_tokens` stop.
fn context_length_refusal(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 413 | 422) {
        return false;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let error = value.get("error").unwrap_or(&value);
        let message = error
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if field_is_context_length(error.get("code"))
            || field_is_context_length(error.get("type"))
            || text_is_context_length(message)
        {
            return true;
        }
    }
    text_is_context_length(body)
}

fn field_is_context_length(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(|value| value.as_str())
        .is_some_and(text_is_context_length)
}

fn text_is_context_length(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "context_length",
        "context-length",
        "context length",
        "context window",
        "maximum context",
        "prompt is too long",
        "prompt too long",
        "too many tokens",
        "token count exceeds",
        "input is too long",
        "input token count exceeds",
    ];
    NEEDLES.iter().any(|needle| text.contains(needle))
}

/// Most tool calls one streamed turn may carry. The endpoint picks each
/// call's index, so an index past this is a malformed stream, never an
/// allocation size.
const MAX_STREAMED_TOOL_CALLS: usize = 128;

/// A streamed chat completion folded back into the whole-response shape.
#[derive(Default)]
struct StreamedTurn {
    /// Bytes after the last complete line.
    pending: Vec<u8>,
    content: String,
    /// `(id, name, arguments)` by stream index.
    tool_calls: Vec<(String, String, String)>,
    usage: Option<serde_json::Value>,
    finish_reason: Option<String>,
}

impl StreamedTurn {
    /// Fold the next bytes of the body. True at the end-of-stream marker;
    /// anything after it is dropped.
    fn read_chunk(&mut self, chunk: &[u8]) -> Result<bool, ModelError> {
        self.pending.extend_from_slice(chunk);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            if self.read_line(&line)? {
                self.pending.clear();
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fold one server-sent event line. True at the end-of-stream marker.
    fn read_line(&mut self, line: &[u8]) -> Result<bool, ModelError> {
        let Ok(line) = std::str::from_utf8(line) else {
            return Ok(false);
        };
        let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
            return Ok(false);
        };
        if data == "[DONE]" {
            return Ok(true);
        }
        let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
            return Ok(false);
        };
        if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
            self.usage = Some(usage.clone());
        }
        if let Some(reason) = event
            .pointer("/choices/0/finish_reason")
            .and_then(|value| value.as_str())
            .filter(|reason| !reason.is_empty())
        {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = event.pointer("/choices/0/delta") else {
            return Ok(false);
        };
        if let Some(text) = delta.get("content").and_then(|text| text.as_str()) {
            shikigami_engine::model::emit_text_delta(text);
            self.content.push_str(text);
        }
        for call in delta
            .get("tool_calls")
            .and_then(|calls| calls.as_array())
            .into_iter()
            .flatten()
        {
            let index = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
            let index = usize::try_from(index)
                .ok()
                .filter(|index| *index < MAX_STREAMED_TOOL_CALLS)
                .ok_or_else(|| {
                    ModelError::Message(format!(
                        "malformed stream: tool call index {index}, but a turn may carry at most \
                         {MAX_STREAMED_TOOL_CALLS} calls"
                    ))
                })?;
            if index >= self.tool_calls.len() {
                self.tool_calls.resize(index + 1, Default::default());
            }
            let (id, name, arguments) = &mut self.tool_calls[index];
            if let Some(value) = call.get("id").and_then(|v| v.as_str()) {
                *id = value.to_owned();
            }
            if let Some(value) = call.pointer("/function/name").and_then(|v| v.as_str()) {
                name.push_str(value);
            }
            if let Some(value) = call.pointer("/function/arguments").and_then(|v| v.as_str()) {
                arguments.push_str(value);
            }
        }
        Ok(false)
    }

    /// The folded turn. A last line without a newline still counts.
    fn into_response(mut self) -> Result<serde_json::Value, ModelError> {
        let last = std::mem::take(&mut self.pending);
        self.read_line(&last)?;
        let tool_calls: Vec<_> = self
            .tool_calls
            .into_iter()
            .map(|(id, name, arguments)| {
                let mut call =
                    serde_json::json!({ "function": { "name": name, "arguments": arguments } });
                if !id.is_empty() {
                    call["id"] = serde_json::json!(id);
                }
                call
            })
            .collect();
        Ok(serde_json::json!({
            "choices": [{
                "message": { "content": self.content, "tool_calls": tool_calls },
                "finish_reason": self.finish_reason,
            }],
            "usage": self.usage,
        }))
    }
}

/// Exponential backoff with ±20% jitter so parallel runs do not retry in lockstep.
fn backoff(retry: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let base = BASE_BACKOFF
        .saturating_mul(1 << retry.min(6))
        .min(MAX_BACKOFF);
    let unit = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish() as f64
        / u64::MAX as f64;
    base.mul_f64(0.8 + 0.4 * unit)
}

#[async_trait]
impl ModelPort for HttpModel {
    fn id(&self) -> &'static str {
        "http"
    }

    /// An unauthenticated GET of the base URL: any HTTP answer, even an
    /// error status, means the address is reachable.
    async fn check_reachable(&self) -> Result<(), ModelError> {
        match self
            .client
            .get(&self.base_url)
            .timeout(REACHABLE_TIMEOUT)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_connect() || error.is_timeout() => {
                Err(ModelError::Unreachable(error.to_string()))
            }
            Err(error) => Err(http_err(error)),
        }
    }

    fn content_digest(&self) -> String {
        self.content_digest.clone()
    }

    fn fresh_for_child(&self, config: &Config) -> Result<Box<dyn ModelPort>, ModelError> {
        Ok(Box::new(Self::from_config_reusing(config, Some(self))?))
    }

    fn content_kinds(&self) -> &'static [ContentPartKind] {
        &[
            ContentPartKind::Text,
            ContentPartKind::Image,
            ContentPartKind::Document,
        ]
    }

    async fn next_turn(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<ModelTurn, ModelError> {
        let mut api_messages = vec![serde_json::json!({"role":"system","content":system})];
        for m in messages {
            api_messages.push(text_chat_message(m));
        }
        self.complete(api_messages, tools).await
    }

    async fn next_content_turn(
        &self,
        system: &str,
        messages: &[ContentMessageV1],
        tools: &[ToolDef],
        capabilities: &ContentCapabilitiesV1,
        resolved_parts: &[ResolvedContentPart],
    ) -> Result<ContentModelTurnV1, ModelError> {
        validate_messages(messages, capabilities)
            .map_err(|error| ModelError::Message(error.to_string()))?;
        let mut api_messages = vec![serde_json::json!({"role":"system","content":system})];
        api_messages.extend(encode_content_messages(messages, resolved_parts)?);
        let turn = self.complete(api_messages, tools).await?;
        Ok(ContentModelTurnV1 {
            text: turn.content,
            output_parts: Vec::new(),
            tool_calls: turn.tool_calls,
            usage: turn.usage,
        })
    }
}

impl HttpModel {
    /// One chat-completions request. A streamed response forwards text deltas
    /// as they arrive and returns the same shape as a whole response. Only
    /// failures before the body is read are transient, so a retry never
    /// follows text an observer has already seen.
    async fn attempt(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, AttemptError> {
        let mut request = self.client.post(url).bearer_auth(&self.api_key).json(body);
        if let Some(outbound) = shikigami_engine::tracing_export::Outbound::current() {
            for (name, value) in outbound.pairs() {
                request = request.header(name, value);
            }
        }
        let mut response = request.send().await.map_err(AttemptError::from_send)?;
        if !response.status().is_success() {
            return Err(AttemptError::from_error_response(response).await);
        }
        let event_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if !event_stream {
            return response
                .json::<serde_json::Value>()
                .await
                .map_err(AttemptError::permanent);
        }
        let mut turn = StreamedTurn::default();
        while let Some(chunk) = response.chunk().await.map_err(AttemptError::permanent)? {
            if turn.read_chunk(&chunk)? {
                break;
            }
        }
        Ok(turn.into_response()?)
    }

    async fn complete(
        &self,
        api_messages: Vec<serde_json::Value>,
        tools: &[ToolDef],
    ) -> Result<ModelTurn, ModelError> {
        let api_tools: Vec<_> = tools
            .iter()
            .map(|t| {
                let params: serde_json::Value =
                    serde_json::from_str(&t.schema).unwrap_or(serde_json::json!({}));
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": params,
                    }
                })
            })
            .collect();

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": api_messages,
            "tools": api_tools,
        });
        if shikigami_engine::model::text_deltas_observed() {
            body["stream"] = serde_json::json!(true);
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        let mut retry = 0;
        let resp = loop {
            let failure = match self.attempt(&url, &body).await {
                Ok(resp) => break resp,
                Err(failure) => failure,
            };
            if !failure.transient || retry == MAX_RETRIES {
                return Err(failure.error);
            }
            retry += 1;
            shikigami_engine::model::note_model_retry(format!(
                "model retry {retry}/{MAX_RETRIES}: {}",
                failure.error
            ));
            tokio::time::sleep(failure.retry_after.unwrap_or_else(|| backoff(retry - 1))).await;
        };

        turn_from_response(&resp)
    }
}

/// Read a chat completion in the whole-response shape as a model turn.
fn turn_from_response(resp: &serde_json::Value) -> Result<ModelTurn, ModelError> {
    let choice = resp
        .pointer("/choices/0/message")
        .ok_or_else(|| ModelError::Message("missing choices".into()))?;
    let content = choice
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(arr) = choice.get("tool_calls").and_then(|t| t.as_array()) {
        for (i, c) in arr.iter().enumerate() {
            let id = c
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&format!("call_{i}"))
                .to_string();
            let name = c
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args_json = c
                .pointer("/function/arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}")
                .to_string();
            tool_calls.push(ToolCall {
                id,
                name,
                args_json,
            });
        }
    }
    let usage = resp.get("usage").and_then(token_usage_from_openai);
    Ok(ModelTurn {
        content,
        tool_calls,
        usage,
        finish_reason: finish_reason_from_openai(resp),
    })
}

/// Fuzz entry: read `data` the way the adapter reads a success body, once as
/// an event stream and once as a whole response. An error is a fine outcome;
/// a panic or a runaway allocation is the bug. Exists only for `fuzz/`
/// (cargo-fuzz sets `cfg(fuzzing)`) and the test that replays its inputs.
#[cfg(any(test, fuzzing))]
pub fn fuzz_response_body(data: &[u8]) {
    let mut turn = StreamedTurn::default();
    let _ = turn
        .read_chunk(data)
        .and_then(|_| turn.into_response())
        .and_then(|resp| turn_from_response(&resp));
    if let Ok(resp) = serde_json::from_slice(data) {
        let _ = turn_from_response(&resp);
    }
}

/// Map OpenAI-compatible `choices[0].finish_reason` onto the closed set.
/// Unknown or missing values stay absent.
fn finish_reason_from_openai(resp: &serde_json::Value) -> Option<ModelFinishReason> {
    resp.pointer("/choices/0/finish_reason")
        .and_then(|value| value.as_str())
        .and_then(ModelFinishReason::parse)
}

/// Map OpenAI-compatible `usage` (and common proxy aliases) onto [`TokenUsage`].
/// Cache counts stay absent when the provider omitted them.
fn token_usage_from_openai(usage: &serde_json::Value) -> Option<TokenUsage> {
    let input = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64());
    let created = usage
        .pointer("/prompt_tokens_details/cache_creation_tokens")
        .or_else(|| usage.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_u64());
    if input == 0 && output == 0 && cached.is_none() && created.is_none() {
        None
    } else {
        Some(TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            cache_creation_input_tokens: created,
        })
    }
}

fn text_chat_message(message: &ChatMessage) -> serde_json::Value {
    if message.role == "tool" {
        serde_json::json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id,
            "content": message.content,
        })
    } else if !message.tool_calls.is_empty() {
        let calls: Vec<_> = message
            .tool_calls
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "arguments": c.args_json,
                    }
                })
            })
            .collect();
        serde_json::json!({
            "role": "assistant",
            "content": message.content,
            "tool_calls": calls,
        })
    } else {
        serde_json::json!({
            "role": message.role,
            "content": message.content,
        })
    }
}

fn encode_content_messages(
    messages: &[ContentMessageV1],
    resolved: &[ResolvedContentPart],
) -> Result<Vec<serde_json::Value>, ModelError> {
    messages
        .iter()
        .map(|message| encode_content_message(message, resolved))
        .collect()
}

fn encode_content_message(
    message: &ContentMessageV1,
    resolved: &[ResolvedContentPart],
) -> Result<serde_json::Value, ModelError> {
    if message.role == "tool" {
        return Ok(serde_json::json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id,
            "content": text_payload(message, resolved)?,
        }));
    }
    if !message.tool_calls.is_empty() {
        let mut calls = Vec::with_capacity(message.tool_calls.len());
        for call in &message.tool_calls {
            calls.push(serde_json::json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": resolve_tool_arguments(call, resolved)?,
                }
            }));
        }
        return Ok(serde_json::json!({
            "role": "assistant",
            "content": visible_text_payload(message, resolved)?,
            "tool_calls": calls,
        }));
    }
    Ok(serde_json::json!({
        "role": message.role,
        "content": encode_parts(&message.parts, resolved)?,
    }))
}

fn text_payload(
    message: &ContentMessageV1,
    resolved: &[ResolvedContentPart],
) -> Result<String, ModelError> {
    let mut text = String::new();
    for descriptor in &message.parts {
        if !is_accepted(descriptor) {
            continue;
        }
        if descriptor.kind != ContentPartKind::Text {
            return Err(ModelError::Message(format!(
                "http adapter cannot place {} on a tool or tool-call message",
                content_kind_name(descriptor.kind)
            )));
        }
        text.push_str(&resolved_text(descriptor, resolved)?);
    }
    Ok(text)
}

fn visible_text_payload(
    message: &ContentMessageV1,
    resolved: &[ResolvedContentPart],
) -> Result<String, ModelError> {
    let mut text = String::new();
    for descriptor in message.parts.iter().filter(|part| is_visible_text(part)) {
        text.push_str(&resolved_text(descriptor, resolved)?);
    }
    Ok(text)
}

fn resolve_tool_arguments(
    call: &ToolCall,
    resolved: &[ResolvedContentPart],
) -> Result<String, ModelError> {
    let part_id = tool_arguments_part_id(&call.args_json)
        .ok_or_else(|| ModelError::Message("content tool arguments are not externalized".into()))?;
    let part = resolved
        .iter()
        .find(|part| part.descriptor.part_id == part_id)
        .ok_or_else(|| {
            ModelError::Message(format!("missing resolved tool arguments `{part_id}`"))
        })?;
    if part.descriptor.kind != ContentPartKind::Text
        || part.descriptor.provenance.source != "model-tool-arguments"
        || !is_accepted(&part.descriptor)
    {
        return Err(ModelError::Message(
            "content tool argument descriptor is missing".into(),
        ));
    }
    match &part.payload {
        ResolvedContent::Text(text) => Ok(text.clone()),
        ResolvedContent::Bytes(_) => Err(ModelError::Message(
            "content tool arguments resolved to bytes".into(),
        )),
    }
}

fn is_accepted(descriptor: &ContentPartDescriptor) -> bool {
    descriptor.disclosure_state == ContentDisclosureState::Accepted
}

fn is_visible_text(descriptor: &ContentPartDescriptor) -> bool {
    is_accepted(descriptor)
        && descriptor.kind == ContentPartKind::Text
        && descriptor.provenance.source != "model-tool-arguments"
}

fn encode_parts(
    parts: &[ContentPartDescriptor],
    resolved: &[ResolvedContentPart],
) -> Result<serde_json::Value, ModelError> {
    let mut encoded = Vec::new();
    for descriptor in parts.iter().filter(|part| is_accepted(part)) {
        encoded.push(encode_part(descriptor, resolved)?);
    }
    Ok(serde_json::Value::Array(encoded))
}

fn encode_part(
    descriptor: &ContentPartDescriptor,
    resolved: &[ResolvedContentPart],
) -> Result<serde_json::Value, ModelError> {
    match descriptor.kind {
        ContentPartKind::Text => Ok(serde_json::json!({
            "type": "text",
            "text": resolved_text(descriptor, resolved)?,
        })),
        ContentPartKind::Image => {
            let bytes = resolved_bytes(descriptor, resolved)?;
            let url = data_url(&descriptor.media_type, bytes);
            Ok(serde_json::json!({
                "type": "image_url",
                "image_url": { "url": url.as_str() },
            }))
        }
        ContentPartKind::Document => match descriptor.media_type.as_str() {
            "application/pdf" => {
                let bytes = resolved_bytes(descriptor, resolved)?;
                Ok(serde_json::json!({
                    "type": "file",
                    "file": {
                        "filename": format!("{}.pdf", descriptor.part_id),
                        "file_data": data_url(&descriptor.media_type, bytes).as_str(),
                    },
                }))
            }
            "text/plain" | "text/markdown" => Ok(serde_json::json!({
                "type": "text",
                "text": resolved_text(descriptor, resolved)?,
            })),
            other => Err(ModelError::Message(format!(
                "http adapter cannot read document media type `{other}`"
            ))),
        },
        other => Err(ModelError::Message(format!(
            "http adapter cannot read {} attachments",
            content_kind_name(other)
        ))),
    }
}

fn resolved_part<'a>(
    descriptor: &ContentPartDescriptor,
    resolved: &'a [ResolvedContentPart],
) -> Result<&'a ResolvedContentPart, ModelError> {
    resolved
        .iter()
        .find(|part| part.descriptor.part_id == descriptor.part_id)
        .ok_or_else(|| {
            ModelError::Message(format!(
                "missing resolved content part `{}`",
                descriptor.part_id
            ))
        })
}

fn resolved_text(
    descriptor: &ContentPartDescriptor,
    resolved: &[ResolvedContentPart],
) -> Result<String, ModelError> {
    match &resolved_part(descriptor, resolved)?.payload {
        ResolvedContent::Text(text) => Ok(text.clone()),
        ResolvedContent::Bytes(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
    }
}

fn resolved_bytes<'a>(
    descriptor: &ContentPartDescriptor,
    resolved: &'a [ResolvedContentPart],
) -> Result<&'a [u8], ModelError> {
    match &resolved_part(descriptor, resolved)?.payload {
        ResolvedContent::Bytes(bytes) => Ok(bytes),
        ResolvedContent::Text(text) => Ok(text.as_bytes()),
    }
}

// One maximum bounded-content history plus per-part data URL headers.
const MAX_DATA_URL_CACHE_BYTES: usize =
    (MAX_CONTENT_AGGREGATE_BYTES as usize).div_ceil(3) * 4 + MAX_CONTENT_PARTS * 128;

#[derive(Default)]
struct DataUrlCache {
    entries: VecDeque<(String, String, Arc<String>)>,
}

impl DataUrlCache {
    fn get_or_encode(&mut self, media_type: &str, digest: String, bytes: &[u8]) -> Arc<String> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|(mime, key, _)| mime == media_type && key == &digest)
            && let Some(entry) = self.entries.remove(index)
        {
            let url = Arc::clone(&entry.2);
            self.entries.push_back(entry);
            return url;
        }
        let url = Arc::new(format!("data:{media_type};base64,{}", encode_base64(bytes)));
        if url.len() <= MAX_DATA_URL_CACHE_BYTES {
            while self.entries.len() >= MAX_CONTENT_PARTS
                || self
                    .entries
                    .iter()
                    .map(|entry| entry.2.len())
                    .sum::<usize>()
                    + url.len()
                    > MAX_DATA_URL_CACHE_BYTES
            {
                self.entries.pop_front();
            }
            self.entries
                .push_back((media_type.to_owned(), digest, Arc::clone(&url)));
        }
        url
    }
}

fn data_url(media_type: &str, bytes: &[u8]) -> Arc<String> {
    // ACP reconstructs adapters between prompts. Keep derived encodings in a
    // bounded process cache; custody and disclosure still resolve on every call.
    static CACHE: OnceLock<Mutex<DataUrlCache>> = OnceLock::new();
    let digest = sha256_digest(bytes);
    match CACHE.get_or_init(Mutex::default).lock() {
        Ok(mut cache) => cache.get_or_encode(media_type, digest, bytes),
        Err(_) => Arc::new(format!("data:{media_type};base64,{}", encode_base64(bytes))),
    }
}

fn content_kind_name(kind: ContentPartKind) -> &'static str {
    match kind {
        ContentPartKind::Text => "text",
        ContentPartKind::Image => "image",
        ContentPartKind::Audio => "audio",
        ContentPartKind::Document => "document",
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0f) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn data_url_cache_evicts_by_recency_and_bounds_retained_bytes() {
        let mut cache = DataUrlCache::default();
        let first = cache.get_or_encode("image/png", sha256_digest(b"first"), b"first");
        for index in 0..MAX_CONTENT_PARTS - 1 {
            let bytes = index.to_string();
            cache.get_or_encode(
                "image/png",
                sha256_digest(bytes.as_bytes()),
                bytes.as_bytes(),
            );
        }
        let touched = cache.get_or_encode("image/png", sha256_digest(b"first"), b"first");
        assert!(Arc::ptr_eq(&first, &touched));
        cache.get_or_encode("image/png", sha256_digest(b"extra"), b"extra");
        let retained = cache.get_or_encode("image/png", sha256_digest(b"first"), b"first");
        assert!(Arc::ptr_eq(&first, &retained));
        assert_eq!(cache.entries.len(), MAX_CONTENT_PARTS);

        for byte in 0..3 {
            let payload = vec![byte; shikigami_engine::content::MAX_CONTENT_PART_BYTES as usize];
            cache.get_or_encode("image/png", sha256_digest(&payload), &payload);
            assert!(
                cache
                    .entries
                    .iter()
                    .map(|entry| entry.2.len())
                    .sum::<usize>()
                    <= MAX_DATA_URL_CACHE_BYTES
            );
        }
        let reencoded = cache.get_or_encode("image/png", sha256_digest(b"first"), b"first");
        assert!(!Arc::ptr_eq(&first, &reencoded));
        assert_eq!(first, reencoded);
    }

    #[test]
    fn data_url_reuses_encoding_for_the_same_bytes_and_media_type() {
        let first = data_url("image/png", b"encoding-reuse-regression");
        let second = data_url("image/png", b"encoding-reuse-regression");
        assert_eq!(first.as_ptr(), second.as_ptr());
        let other_bytes = data_url("image/png", b"changed-payload");
        let other_mime = data_url("application/pdf", b"encoding-reuse-regression");
        assert_ne!(first, other_bytes);
        assert_ne!(first, other_mime);
    }

    use super::*;
    use shikigami_engine::config::Config;
    use shikigami_engine::model::collect_retry_notes;

    fn http_config(key_env: &str, key: &str) -> Config {
        // SAFETY: unique env name per test; this process does not unset it.
        unsafe {
            std::env::set_var(key_env, key);
        }
        let mut config = Config::default();
        config.model.adapter = "http".into();
        config.model.api_key_env = key_env.into();
        config.model.base_url = Some("https://api.openai.com/v1".into());
        config
    }

    /// Serve `responses` in order, one per connection, on an ephemeral port.
    /// Returns the base URL and a handle yielding the requests that arrived.
    fn scripted_provider(
        responses: Vec<&'static str>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut served = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                // Read headers, then the declared body, so the client sees a clean exchange.
                let body_len = loop {
                    let n = stream.read(&mut buf).unwrap();
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break end + 4 + len;
                    }
                };
                while request.len() < body_len {
                    let n = stream.read(&mut buf).unwrap();
                    request.extend_from_slice(&buf[..n]);
                }
                let (status, body) = response.split_once('\n').unwrap_or((response, ""));
                let content_type = if body.starts_with("data:") {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nRetry-After: 0\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                served.push(String::from_utf8_lossy(&request).into_owned());
            }
            served
        });
        (base, handle)
    }

    fn provider_model(base: &str, key_env: &str) -> HttpModel {
        let mut config = http_config(key_env, "test-key");
        config.model.base_url = Some(base.into());
        HttpModel::from_config(&config).unwrap()
    }

    const OK_TURN: &str = r#"200 OK
{"choices":[{"message":{"content":"recovered"}}]}"#;

    #[tokio::test]
    async fn a_traced_turn_sends_traceparent_and_an_untraced_one_does_not() {
        let (base, server) = scripted_provider(vec![OK_TURN, OK_TURN]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_TRACEPARENT_KEY");
        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let outbound = shikigami_engine::tracing_export::Outbound {
            traceparent: traceparent.into(),
            tracestate: None,
        };
        shikigami_engine::tracing_export::Outbound::scope(
            Some(outbound),
            model.next_turn("system", &[], &[]),
        )
        .await
        .unwrap();
        model.next_turn("system", &[], &[]).await.unwrap();

        let requests = server.join().unwrap();
        let header = format!("traceparent: {traceparent}");
        assert!(
            requests[0].to_ascii_lowercase().contains(&header),
            "{}",
            requests[0]
        );
        assert!(!requests[1].to_ascii_lowercase().contains("traceparent"));
    }

    #[tokio::test]
    async fn transient_provider_failures_retry_and_record_each_attempt() {
        let (base, server) = scripted_provider(vec![
            "503 Service Unavailable\n{}",
            "429 Too Many Requests\n{}",
            OK_TURN,
        ]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_RETRY_TRANSIENT_KEY");

        let (turn, notes) = collect_retry_notes(model.next_turn("system", &[], &[])).await;

        assert_eq!(turn.unwrap().content, "recovered");
        assert_eq!(server.join().unwrap().len(), 3);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].starts_with("model retry 1/2:") && notes[0].contains("503"));
        assert!(notes[1].starts_with("model retry 2/2:") && notes[1].contains("429"));
    }

    #[tokio::test]
    async fn streamed_turn_forwards_text_in_order_and_folds_the_whole_turn() {
        let (base, server) = scripted_provider(vec![concat!(
            "200 OK\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",",
            "\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
            "\"function\":{\"arguments\":\"\\\":\\\"a\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        )]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_STREAM_KEY");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let turn = shikigami_engine::model::stream_text_deltas(
            Arc::new(move |text: &str| sink.lock().unwrap().push(text.to_owned())),
            model.next_turn("system", &[], &[]),
        )
        .await
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), ["Hel", "lo"]);
        assert_eq!(turn.content, "Hello");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "c1");
        assert_eq!(turn.tool_calls[0].name, "read_file");
        assert_eq!(turn.tool_calls[0].args_json, r#"{"path":"a"}"#);
        let usage = turn.usage.unwrap();
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_hostile_tool_call_index_is_a_model_error() {
        let (base, server) = scripted_provider(vec![concat!(
            "200 OK\n",
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":18446744073709551615,"function":{"name":"x"}}]}}]}"#,
            "\n\n"
        )]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_HOSTILE_INDEX_KEY");

        let (turn, notes) = collect_retry_notes(model.next_turn("system", &[], &[])).await;

        let error = turn.unwrap_err();
        assert!(error.to_string().contains("tool call index"), "{error}");
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(notes.is_empty(), "a malformed stream is not retried");
    }

    #[test]
    fn saved_fuzz_inputs_replay_without_a_panic() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/regressions/http_response");
        let mut replayed = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            eprintln!("replaying {}", path.display());
            fuzz_response_body(&std::fs::read(&path).unwrap());
            replayed += 1;
        }
        assert!(replayed > 0, "no saved inputs in {}", dir.display());
    }

    #[tokio::test]
    async fn openai_cached_tokens_reach_the_turn_and_absent_ones_do_not() {
        let cached = concat!(
            "200 OK\n",
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":80,"cache_creation_tokens":5}}}"#
        );
        let plain = concat!(
            "200 OK\n",
            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#
        );
        let (base, server) = scripted_provider(vec![cached, plain]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_CACHE_KEY");

        let cached_usage = model
            .next_turn("system", &[], &[])
            .await
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(cached_usage.input_tokens, 100);
        assert_eq!(cached_usage.output_tokens, 7);
        assert_eq!(cached_usage.cached_input_tokens, Some(80));
        assert_eq!(cached_usage.cache_creation_input_tokens, Some(5));

        let plain_usage = model
            .next_turn("system", &[], &[])
            .await
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(plain_usage.cached_input_tokens, None);
        assert_eq!(plain_usage.cache_creation_input_tokens, None);
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn openai_usage_maps_cached_tokens_and_omits_them_when_absent() {
        let openai = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 7,
            "prompt_tokens_details": {
                "cached_tokens": 80,
                "cache_creation_tokens": 5
            }
        });
        let usage = token_usage_from_openai(&openai).unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.cached_input_tokens, Some(80));
        assert_eq!(usage.cache_creation_input_tokens, Some(5));

        let anthropic = serde_json::json!({
            "input_tokens": 50,
            "output_tokens": 2,
            "cache_read_input_tokens": 40,
            "cache_creation_input_tokens": 10
        });
        let usage = token_usage_from_openai(&anthropic).unwrap();
        assert_eq!(usage.cached_input_tokens, Some(40));
        assert_eq!(usage.cache_creation_input_tokens, Some(10));

        let plain = serde_json::json!({"prompt_tokens": 3, "completion_tokens": 2});
        let usage = token_usage_from_openai(&plain).unwrap();
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.cache_creation_input_tokens, None);
        assert!(token_usage_from_openai(&serde_json::json!({})).is_none());
    }

    #[test]
    fn openai_finish_reason_maps_the_closed_set_and_drops_unknown() {
        let length = serde_json::json!({
            "choices": [{ "finish_reason": "length", "message": { "content": "cut" } }]
        });
        assert_eq!(
            finish_reason_from_openai(&length),
            Some(ModelFinishReason::Length)
        );
        let max_tokens = serde_json::json!({
            "choices": [{ "finish_reason": "max_tokens", "message": { "content": "cut" } }]
        });
        assert_eq!(
            finish_reason_from_openai(&max_tokens),
            Some(ModelFinishReason::Length)
        );
        let unknown = serde_json::json!({
            "choices": [{ "finish_reason": "SECRET_REASON", "message": { "content": "ok" } }]
        });
        assert_eq!(finish_reason_from_openai(&unknown), None);
        assert_eq!(
            finish_reason_from_openai(&serde_json::json!({"choices": [{}]})),
            None
        );
    }

    #[tokio::test]
    async fn permanent_provider_failure_fails_without_retry() {
        let (base, server) = scripted_provider(vec!["401 Unauthorized\n{}"]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_RETRY_PERMANENT_KEY");

        let (turn, notes) = collect_retry_notes(model.next_turn("system", &[], &[])).await;

        let error = turn.unwrap_err();
        assert!(error.to_string().contains("401"), "{error}");
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(notes.is_empty());
    }

    #[tokio::test]
    async fn context_length_refusal_is_typed_and_not_retried() {
        const RESPONSE: &str = concat!(
            "400 Bad Request\n",
            r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 8192 tokens."}}"#
        );
        let (base, server) = scripted_provider(vec![RESPONSE]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_CONTEXT_LENGTH_KEY");

        let (turn, notes) = collect_retry_notes(model.next_turn("system", &[], &[])).await;

        assert!(matches!(turn, Err(ModelError::ContextLength)), "{turn:?}");
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(notes.is_empty());
    }

    #[test]
    fn context_length_refusal_reads_provider_bodies_and_ignores_other_400s() {
        let openai = r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#;
        assert!(context_length_refusal(400, openai));
        let anthropic = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 200000 tokens > 190000 maximum"}}"#;
        assert!(context_length_refusal(400, anthropic));
        assert!(context_length_refusal(
            413,
            "input token count exceeds the limit"
        ));
        assert!(!context_length_refusal(
            400,
            r#"{"error":{"code":"invalid_request","message":"missing messages"}}"#
        ));
        assert!(!context_length_refusal(
            503,
            r#"{"error":{"code":"context_length_exceeded"}}"#
        ));
        assert!(!context_length_refusal(
            400,
            r#"{"error":{"message":"max_tokens too high"}}"#
        ));
    }

    #[tokio::test]
    async fn retries_stop_at_the_bound_with_the_last_error() {
        let (base, server) = scripted_provider(vec!["502 Bad Gateway\n{}"; 3]);
        let model = provider_model(&base, "SHIKIGAMI_HTTP_RETRY_BOUND_KEY");

        let (turn, notes) = collect_retry_notes(model.next_turn("system", &[], &[])).await;

        let error = turn.unwrap_err();
        assert!(error.to_string().contains("502"), "{error}");
        assert_eq!(server.join().unwrap().len(), 3);
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn fresh_for_child_reuses_http_client_when_credentials_match() {
        let config = http_config("SHIKIGAMI_HTTP_TEST_KEY_SHARE", "share-key");
        let parent = HttpModel::from_config(&config).unwrap();
        let child = HttpModel::from_config_reusing(&config, Some(&parent)).unwrap();
        assert!(
            Arc::ptr_eq(&parent.client, &child.client),
            "matching adapter/url/key/model must clone the parent HTTP client"
        );
        let boxed = parent.fresh_for_child(&config).unwrap();
        assert_eq!(boxed.id(), "http");
        assert_eq!(boxed.content_digest(), parent.content_digest);
    }

    #[test]
    fn fresh_for_child_rebuilds_http_client_when_endpoint_changes() {
        let config = http_config("SHIKIGAMI_HTTP_TEST_KEY_URL", "url-key");
        let parent = HttpModel::from_config(&config).unwrap();
        let mut other = config.clone();
        other.model.base_url = Some("https://example.invalid/v1".into());
        let child = HttpModel::from_config_reusing(&other, Some(&parent)).unwrap();
        assert!(
            !Arc::ptr_eq(&parent.client, &child.client),
            "a different base_url must construct a new HTTP client"
        );
    }

    #[test]
    fn fresh_for_child_rebuilds_http_client_when_model_changes() {
        let config = http_config("SHIKIGAMI_HTTP_TEST_KEY_MODEL", "model-key");
        let parent = HttpModel::from_config(&config).unwrap();
        let mut other = config.clone();
        other.model.model = "gpt-4.1".into();
        let child = HttpModel::from_config_reusing(&other, Some(&parent)).unwrap();
        assert!(!Arc::ptr_eq(&parent.client, &child.client));
    }

    #[test]
    fn fresh_for_child_rebuilds_http_client_when_api_key_changes() {
        let env = "SHIKIGAMI_HTTP_TEST_KEY_CRED";
        let config = http_config(env, "first-key");
        let parent = HttpModel::from_config(&config).unwrap();
        // SAFETY: this test owns `env` and immediately rebuilds from it.
        unsafe {
            std::env::set_var(env, "second-key");
        }
        let child = HttpModel::from_config_reusing(&config, Some(&parent)).unwrap();
        assert!(!Arc::ptr_eq(&parent.client, &child.client));
    }

    #[test]
    fn fresh_for_child_rebuilds_http_client_when_adapter_changes() {
        let config = http_config("SHIKIGAMI_HTTP_TEST_KEY_ADAPTER", "adapter-key");
        let parent = HttpModel::from_config(&config).unwrap();
        let mut other = config.clone();
        other.model.base_url = Some("http://127.0.0.1:9/v1".into());
        let child = HttpModel::from_config_reusing(&other, Some(&parent)).unwrap();
        assert!(!Arc::ptr_eq(&parent.client, &child.client));
    }

    #[test]
    fn nested_profile_overlay_still_reuses_http_client() {
        let mut config = http_config("SHIKIGAMI_HTTP_TEST_KEY_NESTED", "nested-key");
        config
            .tools
            .mcp_servers
            .push(shikigami_engine::config::McpServerSettings::stdio(
                "demo",
                "mock",
                Vec::new(),
            ));
        let parent = HttpModel::from_config(&config).unwrap();
        config.tools.mode = shikigami_engine::config::PermissionMode::Read;
        config.tools.enabled.clear();
        config.tools.mcp_servers.clear();
        config.run.nested = false;
        config.events.adapter = "none".into();
        let child = HttpModel::from_config_reusing(&config, Some(&parent)).unwrap();
        assert!(
            Arc::ptr_eq(&parent.client, &child.client),
            "explore/plan overlays must not allocate a new HTTP client"
        );
    }

    #[test]
    fn http_adapter_reads_image_and_document() {
        let config = http_config("SHIKIGAMI_HTTP_TEST_KEY_KINDS", "kinds-key");
        let model = HttpModel::from_config(&config).unwrap();
        assert_eq!(
            model.content_kinds(),
            &[
                ContentPartKind::Text,
                ContentPartKind::Image,
                ContentPartKind::Document
            ]
        );
    }

    #[test]
    fn encode_base64_matches_rfc4648() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"Man"), "TWFu");
        assert_eq!(encode_base64(b"Ma"), "TWE=");
        assert_eq!(encode_base64(b"M"), "TQ==");
    }

    #[test]
    fn content_messages_encode_image_url_and_pdf_file() {
        let text = resolved("text-0", ContentPartKind::Text, "text/plain", b"look");
        let image = resolved("part-1", ContentPartKind::Image, "image/png", b"\x89PNG");
        let pdf = resolved(
            "part-2",
            ContentPartKind::Document,
            "application/pdf",
            b"%PDF",
        );
        let messages = vec![ContentMessageV1 {
            role: "user".into(),
            parts: vec![
                text.descriptor.clone(),
                image.descriptor.clone(),
                pdf.descriptor.clone(),
            ],
            tool_call_id: String::new(),
            tool_calls: Vec::new(),
        }];
        let encoded = encode_content_messages(&messages, &[text, image, pdf]).unwrap();
        assert_eq!(encoded.len(), 1);
        let content = encoded[0]["content"].as_array().expect("content array");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "look");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            format!("data:image/png;base64,{}", encode_base64(b"\x89PNG"))
        );
        assert_eq!(content[2]["type"], "file");
        assert_eq!(content[2]["file"]["filename"], "part-2.pdf");
        assert_eq!(
            content[2]["file"]["file_data"],
            format!("data:application/pdf;base64,{}", encode_base64(b"%PDF"))
        );
    }

    #[test]
    fn content_messages_encode_markdown_document_as_text() {
        let markdown = resolved(
            "part-1",
            ContentPartKind::Document,
            "text/markdown",
            b"# notes",
        );
        let messages = vec![ContentMessageV1 {
            role: "user".into(),
            parts: vec![markdown.descriptor.clone()],
            tool_call_id: String::new(),
            tool_calls: Vec::new(),
        }];
        let encoded = encode_content_messages(&messages, &[markdown]).unwrap();
        let content = encoded[0]["content"].as_array().expect("content array");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "# notes");
        assert!(content[0].get("file").is_none());
    }

    #[test]
    fn content_messages_refuse_audio() {
        let audio = resolved("part-1", ContentPartKind::Audio, "audio/wav", b"RIFF");
        let messages = vec![ContentMessageV1 {
            role: "user".into(),
            parts: vec![audio.descriptor.clone()],
            tool_call_id: String::new(),
            tool_calls: Vec::new(),
        }];
        let err = encode_content_messages(&messages, &[audio]).unwrap_err();
        assert!(err.to_string().contains("cannot read audio"), "{err}");
    }

    #[test]
    fn content_messages_resolve_externalized_tool_arguments() {
        let text = resolved("text-0", ContentPartKind::Text, "text/plain", b"hello");
        let mut args = resolved(
            "args-0",
            ContentPartKind::Text,
            "text/plain",
            br#"{"path":"a.txt"}"#,
        );
        args.descriptor.provenance.source = "model-tool-arguments".into();
        let messages = vec![ContentMessageV1 {
            role: "assistant".into(),
            parts: vec![text.descriptor.clone(), args.descriptor.clone()],
            tool_call_id: String::new(),
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "write_file".into(),
                args_json: r#"{"shikigami_content_arguments_part_id":"args-0"}"#.into(),
            }],
        }];
        let encoded = encode_content_messages(&messages, &[text, args]).unwrap();
        assert_eq!(encoded[0]["content"], "hello");
        assert_eq!(
            encoded[0]["tool_calls"][0]["function"]["name"],
            "write_file"
        );
        assert_eq!(
            encoded[0]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"a.txt"}"#
        );
        let content = encoded[0]["content"].as_str().unwrap();
        assert!(
            !content.contains("a.txt"),
            "tool arguments must not leak into assistant prose: {content}"
        );
    }

    #[test]
    fn content_messages_skip_undisclosed_parts() {
        let text = resolved("text-0", ContentPartKind::Text, "text/plain", b"look");
        let mut redacted = resolved("part-1", ContentPartKind::Image, "image/png", b"\x89PNG");
        redacted.descriptor.disclosure_state = ContentDisclosureState::Redacted;
        redacted.descriptor.disclosure_reason = "policy".into();
        let mut omitted = resolved(
            "part-2",
            ContentPartKind::Document,
            "application/pdf",
            b"%PDF",
        );
        omitted.descriptor.disclosure_state = ContentDisclosureState::Omitted;
        omitted.descriptor.disclosure_reason = "too large".into();
        let messages = vec![ContentMessageV1 {
            role: "user".into(),
            parts: vec![
                text.descriptor.clone(),
                redacted.descriptor.clone(),
                omitted.descriptor.clone(),
            ],
            tool_call_id: String::new(),
            tool_calls: Vec::new(),
        }];
        let encoded = encode_content_messages(&messages, &[text]).unwrap();
        let content = encoded[0]["content"].as_array().expect("content array");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "look");
    }

    fn resolved(
        part_id: &str,
        kind: ContentPartKind,
        media_type: &str,
        payload: &[u8],
    ) -> ResolvedContentPart {
        let descriptor = ContentPartDescriptor {
            part_id: part_id.into(),
            kind,
            media_type: media_type.into(),
            byte_length: payload.len() as u64,
            sha256_digest: shikigami_engine::content::sha256_digest(payload),
            reference: format!("mem:{part_id}"),
            provenance: shikigami_engine::content::ContentProvenanceV1 {
                source: "test".into(),
                source_id: part_id.into(),
                source_version: "1".into(),
                observed_at_ms: 0,
            },
            disclosure_state: ContentDisclosureState::Accepted,
            disclosure_reason: String::new(),
        };
        ResolvedContentPart {
            descriptor,
            payload: if kind == ContentPartKind::Text {
                ResolvedContent::Text(String::from_utf8(payload.to_vec()).unwrap())
            } else {
                ResolvedContent::Bytes(payload.to_vec().into())
            },
        }
    }
}
