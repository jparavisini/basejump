use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use crate::config::{CoordinateSpace, EndpointConfig};
use crate::http::{
    RetryOrBuildError, build_http_client, send_with_transient_retry, try_send_with_transient_retry,
};
pub use crate::reflex::{
    SystemOneRoute, extract_known_app_name, extract_space_digit, extract_web_search_query,
    extract_web_search_query_for,
};
pub use crate::tools::{background_tool_definitions, tool_definitions};

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("HTTP error calling {url}: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("LLM endpoint returned status {status}: {body}")]
    ApiStatus { status: u16, body: String },
    #[error("failed to parse LLM response: {0}")]
    Parse(String),
    #[error("request aborted by kill switch")]
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON string of arguments as returned by OpenAI-compatible APIs.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmMessage {
    System(String),
    User {
        text: String,
        image_data_url: Option<String>,
    },
    Assistant {
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        name: String,
        content: String,
    },
}

impl LlmMessage {
    pub fn to_openai_json(&self) -> Value {
        match self {
            Self::System(text) => json!({
                "role": "system",
                "content": text,
            }),
            Self::User {
                text,
                image_data_url: None,
            } => json!({
                "role": "user",
                "content": text,
            }),
            Self::User {
                text,
                image_data_url: Some(url),
            } => json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": text },
                    { "type": "image_url", "image_url": { "url": url } }
                ]
            }),
            Self::Assistant {
                content,
                tool_calls,
            } => {
                let mut obj = json!({
                    "role": "assistant",
                    "content": content,
                });
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                }
                            })
                        })
                        .collect();
                    obj["tool_calls"] = Value::Array(calls);
                }
                obj
            }
            Self::Tool {
                tool_call_id,
                name,
                content,
            } => json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "name": name,
                "content": content,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait LlmClient: Send + Sync {
    fn complete<'a>(
        &'a self,
        messages: &'a [LlmMessage],
        tools: &'a [Value],
        is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> BoxFuture<'a, Result<LlmResponse, LlmError>>;
}

/// Converts coordinates emitted by the VLM into normalized `[0.0, 1.0]` frame coordinates.
pub fn model_point_to_norm(
    x: f64,
    y: f64,
    space: CoordinateSpace,
    sent_width: u32,
    sent_height: u32,
) -> (f64, f64) {
    match space {
        CoordinateSpace::Pixels => {
            let w = (sent_width.max(1)) as f64;
            let h = (sent_height.max(1)) as f64;
            ((x / w).clamp(0.0, 1.0), (y / h).clamp(0.0, 1.0))
        }
        CoordinateSpace::Norm1000 => ((x / 1000.0).clamp(0.0, 1.0), (y / 1000.0).clamp(0.0, 1.0)),
    }
}

pub struct OpenAiClient {
    http: Arc<reqwest::Client>,
    endpoint: EndpointConfig,
}

impl OpenAiClient {
    pub fn new(endpoint: EndpointConfig) -> Result<Self, LlmError> {
        let http = build_http_client(Duration::from_secs(10), Duration::from_secs(120)).map_err(
            |source| LlmError::Http {
                url: endpoint.chat_completions_url(),
                source,
            },
        )?;
        Ok(Self::with_http(endpoint, Arc::new(http)))
    }

    pub fn with_http(endpoint: EndpointConfig, http: Arc<reqwest::Client>) -> Self {
        Self { http, endpoint }
    }
}

impl LlmClient for OpenAiClient {
    fn complete<'a>(
        &'a self,
        messages: &'a [LlmMessage],
        tools: &'a [Value],
        is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
        Box::pin(async move {
            if is_aborted() {
                return Err(LlmError::Aborted);
            }

            let url = self.endpoint.chat_completions_url();
            let mut body = json!({
                "model": self.endpoint.model,
                "messages": messages.iter().map(LlmMessage::to_openai_json).collect::<Vec<_>>(),
                "stream": true,
            });
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.to_vec());
                body["tool_choice"] = Value::String("auto".to_string());
            }
            if let Some(effort) = self.endpoint.reasoning_effort.as_api_str() {
                body["reasoning_effort"] = Value::String(effort.to_string());
            }
            let api_key = self.endpoint.resolve_api_key();

            let resp = send_with_transient_retry(&url, || {
                let mut req = self
                    .http
                    .post(&url)
                    .timeout(Duration::from_secs(120))
                    .json(&body);
                if let Some(key) = &api_key {
                    req = req.bearer_auth(key);
                }
                req
            })
            .await
            .map_err(|source| LlmError::Http {
                url: url.clone(),
                source,
            })?;

            if is_aborted() {
                return Err(LlmError::Aborted);
            }

            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(LlmError::ApiStatus {
                    status: status.as_u16(),
                    body: text,
                });
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if content_type.contains("application/json") {
                let raw = resp.text().await.map_err(|source| LlmError::Http {
                    url: url.clone(),
                    source,
                })?;
                return parse_non_streaming_response(&raw);
            }

            let mut stream = resp.bytes_stream();
            let mut acc = SseAccumulator::default();

            while let Some(chunk_res) = stream.next().await {
                if is_aborted() {
                    return Err(LlmError::Aborted);
                }
                let bytes = chunk_res.map_err(|source| LlmError::Http {
                    url: url.clone(),
                    source,
                })?;
                acc.feed_bytes(&bytes)?;
            }
            acc.finish_bytes()?;

            Ok(acc.finish())
        })
    }
}

/// Byte-buffered SSE accumulator: splits on raw `b'\n'` before UTF-8 decoding so multi-byte
/// characters (like `—` = `E2 80 94`) split across TCP frames are never corrupted.
#[derive(Default)]
struct SseAccumulator {
    raw_buf: Vec<u8>,
    content: String,
    tool_calls: BTreeMap<usize, ToolCall>,
}

impl SseAccumulator {
    fn feed_bytes(&mut self, chunk: &[u8]) -> Result<(), LlmError> {
        self.raw_buf.extend_from_slice(chunk);
        let mut start = 0usize;
        while let Some(rel) = self.raw_buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            let mut line_bytes = &self.raw_buf[start..end];
            if line_bytes.ends_with(b"\r") {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            let line = String::from_utf8_lossy(line_bytes).into_owned();
            self.feed_line(&line)?;
            start = end + 1;
        }
        if start > 0 {
            self.raw_buf.drain(..start);
        }
        Ok(())
    }

    fn finish_bytes(&mut self) -> Result<(), LlmError> {
        if !self.raw_buf.is_empty() {
            let tail = std::mem::take(&mut self.raw_buf);
            let line = String::from_utf8_lossy(&tail);
            if !line.trim().is_empty() {
                self.feed_line(line.trim())?;
            }
        }
        Ok(())
    }

    fn feed_line(&mut self, line: &str) -> Result<(), LlmError> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Ok(());
        }
        let Some(data) = trimmed.strip_prefix("data:") else {
            return Ok(());
        };
        let data = data.trim();
        if data == "[DONE]" || data.is_empty() {
            return Ok(());
        }

        let val: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Parse(format!("{e}: {data}")))?;
        let Some(choice) = val
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
        else {
            return Ok(());
        };
        let Some(delta) = choice.get("delta") else {
            return Ok(());
        };

        if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
            self.content.push_str(c);
        }

        if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
            for item in calls {
                let idx = item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let entry = self.tool_calls.entry(idx).or_insert_with(|| ToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                });
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    entry.id.push_str(id);
                }
                if let Some(func) = item.get("function") {
                    if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                        entry.name.push_str(name);
                    }
                    match func.get("arguments") {
                        Some(Value::String(args)) => entry.arguments.push_str(args),
                        Some(other) if !other.is_null() => {
                            entry.arguments.push_str(&other.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(())
    }

    fn finish(self) -> LlmResponse {
        let content = if self.content.is_empty() {
            None
        } else {
            Some(self.content)
        };
        let tool_calls = self
            .tool_calls
            .into_values()
            .enumerate()
            .map(|(i, mut tc)| {
                if tc.id.is_empty() {
                    tc.id = format!("call_{i}");
                }
                tc
            })
            .collect();
        LlmResponse {
            content,
            tool_calls,
        }
    }
}

fn parse_non_streaming_response(raw: &str) -> Result<LlmResponse, LlmError> {
    let val: Value = serde_json::from_str(raw).map_err(|e| LlmError::Parse(e.to_string()))?;
    let msg = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .ok_or_else(|| LlmError::Parse("missing choices[0].message".into()))?;

    let content = msg
        .get("content")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());

    let mut tool_calls = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(|v| v.as_array()) {
        for (i, tc) in calls.iter().enumerate() {
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{i}"));
            let func = tc
                .get("function")
                .ok_or_else(|| LlmError::Parse("tool_call missing function".into()))?;
            let name = func
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| LlmError::Parse("tool_call missing function.name".into()))?
                .to_string();
            let arguments = match func.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "{}".to_string(),
            };
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }

    Ok(LlmResponse {
        content,
        tool_calls,
    })
}

/// OpenAI-compatible Speech-to-Text client (`/v1/audio/transcriptions`).
pub struct SttClient {
    http: Arc<reqwest::Client>,
    endpoint: EndpointConfig,
}

impl SttClient {
    pub fn new(endpoint: EndpointConfig) -> Result<Self, LlmError> {
        let http = build_http_client(Duration::from_secs(5), Duration::from_secs(30)).map_err(
            |source| LlmError::Http {
                url: endpoint.transcriptions_url(),
                source,
            },
        )?;
        Ok(Self::with_http(endpoint, Arc::new(http)))
    }

    pub fn with_http(endpoint: EndpointConfig, http: Arc<reqwest::Client>) -> Self {
        Self { http, endpoint }
    }

    pub async fn transcribe_wav(&self, wav_bytes: Vec<u8>) -> Result<String, LlmError> {
        let url = self.endpoint.transcriptions_url();
        let api_key = self.endpoint.resolve_api_key();

        let resp = try_send_with_transient_retry(&url, || {
            let file_part = reqwest::multipart::Part::bytes(wav_bytes.clone())
                .file_name("utterance.wav")
                .mime_str("audio/wav")
                .map_err(|e| LlmError::Parse(e.to_string()))?;
            let form = reqwest::multipart::Form::new()
                .text("model", self.endpoint.model.clone())
                .part("file", file_part);
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(30))
                .multipart(form);
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            Ok(req)
        })
        .await
        .map_err(|e| match e {
            RetryOrBuildError::Build(err) => err,
            RetryOrBuildError::Http(source) => LlmError::Http {
                url: url.clone(),
                source,
            },
        })?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|source| LlmError::Http { url, source })?;
        if !status.is_success() {
            return Err(LlmError::ApiStatus {
                status: status.as_u16(),
                body,
            });
        }
        let val: Value = serde_json::from_str(&body).map_err(|e| LlmError::Parse(e.to_string()))?;
        Ok(val
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string())
    }
}

/// OpenAI-compatible Text-to-Speech client (`/v1/audio/speech`).
pub struct TtsClient {
    http: Arc<reqwest::Client>,
    endpoint: EndpointConfig,
}

impl TtsClient {
    pub fn new(endpoint: EndpointConfig) -> Result<Self, LlmError> {
        let http = build_http_client(Duration::from_secs(5), Duration::from_secs(30)).map_err(
            |source| LlmError::Http {
                url: endpoint.speech_url(),
                source,
            },
        )?;
        Ok(Self::with_http(endpoint, Arc::new(http)))
    }

    pub fn with_http(endpoint: EndpointConfig, http: Arc<reqwest::Client>) -> Self {
        Self { http, endpoint }
    }

    pub async fn synthesize_wav(&self, text: &str) -> Result<Vec<u8>, LlmError> {
        self.synthesize_wav_with_voice(text, None).await
    }

    pub fn default_voice(&self) -> String {
        self.endpoint
            .voice
            .clone()
            .unwrap_or_else(|| "af_heart".to_string())
    }

    pub async fn synthesize_wav_with_voice(
        &self,
        text: &str,
        voice_override: Option<&str>,
    ) -> Result<Vec<u8>, LlmError> {
        let url = self.endpoint.speech_url();
        let voice = voice_override
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.default_voice());
        let body = json!({
            "model": self.endpoint.model,
            "voice": voice,
            "input": text,
            "response_format": "wav",
        });
        let api_key = self.endpoint.resolve_api_key();

        let resp = send_with_transient_retry(&url, || {
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(30))
                .json(&body);
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            req
        })
        .await
        .map_err(|source| LlmError::Http {
            url: url.clone(),
            source,
        })?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(LlmError::ApiStatus {
                status: status.as_u16(),
                body: err_body,
            });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|source| LlmError::Http { url, source })?;
        Ok(bytes.to_vec())
    }
}

/// Optional dedicated GUI grounder resolving semantic target descriptions into normalized `[0.0, 1.0]`.
pub struct GrounderClient {
    http: Arc<reqwest::Client>,
    endpoint: EndpointConfig,
}

impl GrounderClient {
    pub fn new(endpoint: EndpointConfig) -> Result<Self, LlmError> {
        let http = build_http_client(Duration::from_secs(5), Duration::from_secs(45)).map_err(
            |source| LlmError::Http {
                url: endpoint.chat_completions_url(),
                source,
            },
        )?;
        Ok(Self::with_http(endpoint, Arc::new(http)))
    }

    pub fn with_http(endpoint: EndpointConfig, http: Arc<reqwest::Client>) -> Self {
        Self { http, endpoint }
    }

    pub async fn locate(
        &self,
        jpeg_data_url: &str,
        sent_width: u32,
        sent_height: u32,
        target: &str,
    ) -> Result<(f64, f64), LlmError> {
        let url = self.endpoint.chat_completions_url();
        let coord_desc = match self.endpoint.coordinate_space {
            CoordinateSpace::Pixels => format!("pixel coordinates in {sent_width}x{sent_height}"),
            CoordinateSpace::Norm1000 => "normalized coordinates on 0..1000".to_string(),
        };
        let body = json!({
            "model": self.endpoint.model,
            "temperature": 0.0,
            "messages": [
                {
                    "role": "system",
                    "content": format!("Locate the exact center of the requested UI element in {coord_desc}. Respond ONLY with JSON: {{\"x\": <number>, \"y\": <number>}}.")
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": format!("Target: {target}") },
                        { "type": "image_url", "image_url": { "url": jpeg_data_url } }
                    ]
                }
            ]
        });
        let api_key = self.endpoint.resolve_api_key();

        let resp = send_with_transient_retry(&url, || {
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(45))
                .json(&body);
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            req
        })
        .await
        .map_err(|source| LlmError::Http {
            url: url.clone(),
            source,
        })?;

        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|source| LlmError::Http { url, source })?;
        if !status.is_success() {
            return Err(LlmError::ApiStatus {
                status: status.as_u16(),
                body: raw,
            });
        }
        let parsed = parse_non_streaming_response(&raw)?;
        let text = parsed.content.unwrap_or_default();
        let (x, y) = parse_xy_from_text(&text).ok_or_else(|| {
            LlmError::Parse(format!("grounder returned unparseable coords: {text}"))
        })?;
        Ok(model_point_to_norm(
            x,
            y,
            self.endpoint.coordinate_space,
            sent_width,
            sent_height,
        ))
    }
}

/// Optional System-1 fast classifier (`[gate]`, e.g. H2O-Lightning-4B `/v1/decisions` or fast 4B
/// `/v1/chat/completions`) for ambient-chatter filtering, sub-second reflex routing, and risk scoring.
pub struct SystemOneGateClient {
    http: Arc<reqwest::Client>,
    endpoint: EndpointConfig,
}

impl SystemOneGateClient {
    pub fn new(endpoint: EndpointConfig) -> Result<Self, LlmError> {
        let http = build_http_client(Duration::from_secs(3), Duration::from_secs(8)).map_err(
            |source| LlmError::Http {
                url: endpoint.chat_completions_url(),
                source,
            },
        )?;
        Ok(Self::with_http(endpoint, Arc::new(http)))
    }

    pub fn with_http(endpoint: EndpointConfig, http: Arc<reqwest::Client>) -> Self {
        Self { http, endpoint }
    }

    /// Single-shot 2-question System-1 router (`H2O-Lightning-4B` `/v1/decisions`).
    #[allow(clippy::too_many_arguments)]
    pub async fn route_utterance(
        &self,
        transcript: &str,
        assistant_name: &str,
        heard_name: bool,
        active_app: Option<&str>,
        recent_context: Option<&str>,
        ambient_recent: &[String],
        window_open: bool,
        awaiting_reply: bool,
        media_playing: bool,
    ) -> SystemOneRoute {
        if !self.endpoint.uses_decisions_api() {
            let ok = self
                .is_addressed_to_assistant(
                    transcript,
                    assistant_name,
                    active_app,
                    recent_context,
                    awaiting_reply || window_open,
                )
                .await;
            return if ok {
                SystemOneRoute::EscalatePlannerVision
            } else {
                SystemOneRoute::Ignore
            };
        }

        let app_ctx = active_app.unwrap_or("unknown");
        let conv_ctx = recent_context.unwrap_or("none");
        let ambient_ctx = if ambient_recent.is_empty() {
            "none".to_string()
        } else {
            ambient_recent
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(" -> ")
        };
        let conversation_state_note = if awaiting_reply {
            " ACTIVE CONVERSATION (AWAITING REPLY): The assistant JUST asked the user a question or opened a compose/action flow above. Both short replies ('yes', 'no', 'go ahead', 'do it') AND multi-sentence explanations, instructions, or email/message dictation describing what to write (even when mentioning family, kids, teachers, or events as the topic of the email/task) ARE addressed to the assistant — NOT ignore."
        } else if window_open {
            " ACTIVE CONVERSATION: The user was just working with the assistant moments ago (see Last assistant exchange). Follow-up desktop/email/browser commands, clicks, dictations, questions about what is on screen, and refinements ARE addressed to the assistant even without repeating its name."
        } else {
            ""
        };
        let media_note = if media_playing {
            if awaiting_reply || window_open {
                " Note: system audio may be active — ignore only obvious song lyrics or unrelated media playback, NOT the user replying to the active task."
            } else {
                " System audio/music is currently playing — reject song lyrics, podcasts, or media speech."
            }
        } else {
            ""
        };
        let input = format!(
            "Assistant name: {assistant_name}.\n\
             Active app: {app_ctx}.\n\
             Last assistant exchange: {conv_ctx}.{conversation_state_note}{media_note}\n\
             Recent room speech (last 30s): {ambient_ctx}.\n\
             Latest utterance: \"{transcript}\""
        );

        let choices = json!([
            { "value": "ignore", "description": "Side conversation addressed TO family/people/pets (dogs/cats), physical-world questions, unrelated exclamations, media/song lyrics, or clipped noise fragments" },
            { "value": "focus_personal_chrome", "description": "Switch to or open the personal Google Chrome window ONLY when the speaker explicitly says 'Chrome' or 'browser' and asks for no specific tab or other app" },
            { "value": "focus_work_chrome", "description": "Switch to or open the work Google Chrome window ONLY when the speaker explicitly asks for work Chrome / work browser" },
            { "value": "focus_app", "description": "ONLY a standalone request to open, focus, or switch to a named desktop app other than Chrome (e.g. 'open Slack', 'open Spotify', 'open Notes' — NOT a Chrome browser tab and NOT multi-step commands)" },
            { "value": "open_proton_mail", "description": "ONLY a standalone request to switch to / open personal email or Proton Mail with NO other action (NEVER for 'start a new message', composing, archiving, or searching)" },
            { "value": "open_proton_calendar", "description": "ONLY a standalone request to open personal calendar with NO other action" },
            { "value": "open_gmail", "description": "ONLY a standalone request to switch to / open Gmail or work email with NO other action" },
            { "value": "open_google_calendar", "description": "ONLY a standalone request to open Google Calendar or work calendar with NO other action" },
            { "value": "go_to_inbox", "description": "Navigate back to the Inbox view inside the current email app (e.g. 'go back to the inbox', 'show inbox')" },
            { "value": "web_search", "description": "Run a fresh Google web search in Chrome (e.g. 'Google flight status', 'search Google for weather', 'search the web for ...')" },
            { "value": "close_tab", "description": "Close the current single browser tab (e.g. 'close this tab', NOT closing multiple named tabs)" },
            { "value": "new_tab", "description": "ONLY open a single blank browser tab with NO URL or follow-up action" },
            { "value": "switch_space", "description": "Switch desktop workspace/space to a specific number 1-9 (e.g. 'go to space 3')" },
            { "value": "move_to_space", "description": "Move the current window to workspace/space 1-9 (e.g. 'move this to space 5')" },
            { "value": "toggle_fullscreen", "description": "Toggle fullscreen on the current window" },
            { "value": "presence_check", "description": format!("ONLY a simple greeting, bare name call ('{assistant_name}'), 'are you there/listening?', or 'what is your name?' — NEVER questions like 'did you hear what I just said?' or 'what is my name?'") },
            { "value": "escalate_planner_text", "description": "Pure CLI, conversational, or text question directed at the assistant (e.g. tasks, terminal sessions, browser tab counts, messages, Spotify, 'did you hear what I just said?', 'what is my name', date/time)" },
            { "value": "escalate_planner_vision", "description": "Desktop task, follow-up, or dictation directed at the assistant (clicking/loading an email, starting/composing/drafting an email or explaining what to write in it, archiving, switching to a named browser tab, or answering the assistant's last question)" }
        ]);

        let predicate_instructions = if awaiting_reply || window_open {
            format!(
                "The user is currently in an ACTIVE desktop conversation with their AI assistant ({assistant_name}). Answer TRUE if the latest utterance is a computer/desktop/email command, a direct reply to the assistant's question, background context or dictation for a draft/email/task (even if it mentions family members or colleagues as the subject of the email), or a question for {assistant_name}. Answer FALSE ONLY if the speaker is clearly talking TO another person or pet in the room, reacting to something unrelated in the room, or if it is background music/TV."
            )
        } else {
            format!(
                "This microphone sits in a shared room or office where the user may talk to other people or pets. Answer TRUE ONLY if the latest utterance is clearly a computer/desktop command, a direct question intended specifically for the AI computer assistant ({assistant_name}), or a direct reply to the assistant's just-asked question. Answer FALSE if it continues a human/pet conversation in the room, asks someone in the room for a physical object, talks to a person/pet/animal, exclaims, or narrates without instructing the computer."
            )
        };

        let body = json!({
            "model": self.endpoint.model,
            "input": input,
            "questions": [
                {
                    "type": "predicate",
                    "instructions": predicate_instructions
                },
                {
                    "type": "choice",
                    "instructions": "If addressed to the assistant, select the exact route. Otherwise select 'ignore'. Only pick a fast reflex when the entire request is that single simple action.",
                    "choices": choices
                }
            ]
        });

        let Ok(resp) = self.post_decisions(&body).await else {
            return SystemOneRoute::Ignore;
        };
        let Some(answers) = resp.get("answers").and_then(|a| a.as_array()) else {
            return SystemOneRoute::Ignore;
        };
        let addr_prob = answers
            .first()
            .and_then(|a| a.get("probability"))
            .and_then(|f| f.as_f64())
            .unwrap_or(0.0);

        let route_ans = answers.get(1);
        let choice = route_ans
            .and_then(|a| a.get("choice"))
            .and_then(|s| s.as_str())
            .unwrap_or("ignore");
        let choice_conf = route_ans
            .and_then(|a| a.get("confidence"))
            .and_then(|f| f.as_f64())
            .unwrap_or(0.0);

        let choice_values: Vec<&str> = choices
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.get("value").and_then(|v| v.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        let (combined_escalate_prob, ignore_prob) =
            extract_escalation_probs(route_ans, &choice_values);

        tracing::debug!(
            transcript = %transcript,
            addr_prob = format_args!("{addr_prob:.3}"),
            choice,
            choice_conf = format_args!("{choice_conf:.2}"),
            combined_escalate = ?combined_escalate_prob,
            ignore_prob = ?ignore_prob,
            heard_name,
            window_open,
            awaiting_reply,
            "Lightning 2-question decision"
        );

        evaluate_decisions_answer_with_probs(
            transcript,
            assistant_name,
            addr_prob,
            choice,
            choice_conf,
            combined_escalate_prob,
            ignore_prob,
            heard_name,
            window_open,
            awaiting_reply,
        )
    }

    /// Returns true if `transcript` is directed at the desktop assistant rather than background chatter.
    pub async fn is_addressed_to_assistant(
        &self,
        transcript: &str,
        assistant_name: &str,
        active_app: Option<&str>,
        recent_context: Option<&str>,
        awaiting_reply: bool,
    ) -> bool {
        if self.endpoint.uses_decisions_api() {
            let app_ctx = active_app.unwrap_or("unknown");
            let conv_ctx = recent_context.unwrap_or("none");
            let awaiting_note = if awaiting_reply {
                " The assistant JUST asked a question above — short answers like 'yes', 'yeah', 'no', 'sure', 'go ahead' ARE addressed to the assistant."
            } else {
                ""
            };
            let body = json!({
                "model": self.endpoint.model,
                "input": format!("Assistant name: {assistant_name}. Active app: {app_ctx}. Recent conversation: {conv_ctx}.{awaiting_note}\nHeard: \"{transcript}\""),
                "questions": [{
                    "type": "predicate",
                    "instructions": format!("Is the speaker directly addressing their desktop AI assistant named {assistant_name} (a command, steering instruction, question, or reply) rather than talking to another person, pet, or background music/media?")
                }]
            });
            return match self.post_decisions(&body).await {
                Ok(resp) => resp
                    .get("answers")
                    .and_then(|a| a.as_array())
                    .and_then(|a| a.first())
                    .and_then(|a| a.get("probability"))
                    .and_then(|p| p.as_f64())
                    .map(|p| p >= 0.55)
                    .unwrap_or(false),
                Err(_) => false,
            };
        }

        let app_ctx = active_app.unwrap_or("unknown");
        let conv_ctx = recent_context.unwrap_or("none (no active conversation)");
        let awaiting_note = if awaiting_reply {
            "\nNOTE: The assistant JUST asked the user a question above. Clear answers, rejections, or corrections (\"yes\", \"yeah\", \"yeah, that's a good idea\", \"sure\", \"go ahead\", \"do it\", \"no\", \"no thanks\", \"no, deselect\", \"deselect\", \"undo\", \"never mind\") ARE directed at the assistant (-> true). Bare vague single words that do NOT answer the question (\"start\", \"um\", \"well\", \"huh\", \"okay\") are NOT enough (-> false)."
        } else {
            ""
        };
        let prompt = format!(
            "You filter microphone transcripts for a hands-free desktop AI assistant named {assistant_name}.\n\
             Active app: {app_ctx}\n\
             Recent conversation: {conv_ctx}{awaiting_note}\n\
             Heard: \"{transcript}\"\n\n\
             Decide if the speaker is talking TO the assistant:\n\
             - true: ANY imperative computer/app/UI command or correction (e.g. \"open...\", \"go back to Rex\", \"deselect\", \"no, deselect\", \"hit archive...\", \"click...\", \"undo\", \"tell the Rex session...\", \"check my tasks...\"), mentioning '{assistant_name}', a direct greeting or question to the assistant, OR a clear follow-up/answer continuing the recent conversation.\n\
             - false: talking to another person or pet (\"Honey, look\", \"Sit down\", \"You both?\", \"Mom...\"), room commentary, TV/media speech, or bare vague single words (\"start\", \"uh huh\", \"so\", \"oh\") that are not a clear command or yes/no answer.\n\n\
             Reply ONLY with JSON: {{\"addressed\": true}} or {{\"addressed\": false}}."
        );
        match self.ask_json(&prompt).await {
            Ok(v) => v
                .get("addressed")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            Err(_) => false,
        }
    }

    /// Returns `Some(reason)` if the System-1 gate flags an action as destructive/irreversible.
    pub async fn assess_action_risk(
        &self,
        action_summary: &str,
        target_label: Option<&str>,
        window_title: Option<&str>,
    ) -> Option<String> {
        if self.endpoint.uses_decisions_api() {
            let body = json!({
                "model": self.endpoint.model,
                "input": format!(
                    "Action: {action_summary}\nUI target: {}\nWindow: {}",
                    target_label.unwrap_or("unknown"),
                    window_title.unwrap_or("unknown"),
                ),
                "questions": [{
                    "type": "predicate",
                    "instructions": "Is this desktop action destructive, irreversible, bulk-mutating (e.g. archiving/deleting/moving many emails or confirming a destructive modal), financial, or sending external communication (email/message/payment/delete)?"
                }]
            });
            let resp = self.post_decisions(&body).await.ok()?;
            let prob = resp
                .get("answers")
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .and_then(|a| a.get("probability"))
                .and_then(|p| p.as_f64())?;
            return if prob >= 0.72 {
                Some(format!(
                    "flagged as risky by System-1 ({:.0}%)",
                    prob * 100.0
                ))
            } else {
                None
            };
        }

        let prompt = format!(
            "Action: {action_summary}\nUI target: {}\nWindow: {}\n\
             Is this action destructive, irreversible, bulk-mutating (e.g. archiving/deleting/moving many emails or confirming a modal dialog), financial, or sending external communication (email/message/payment/delete)?\n\
             Reply ONLY with JSON: {{\"risky\": true, \"reason\": \"...\"}} or {{\"risky\": false}}.",
            target_label.unwrap_or("unknown"),
            window_title.unwrap_or("unknown"),
        );
        let val = self.ask_json(&prompt).await.ok()?;
        if val.get("risky").and_then(|b| b.as_bool()).unwrap_or(false) {
            Some(
                val.get("reason")
                    .and_then(|s| s.as_str())
                    .unwrap_or("flagged as risky by System-1 gate")
                    .to_string(),
            )
        } else {
            None
        }
    }

    async fn post_decisions(&self, body: &Value) -> Result<Value, LlmError> {
        let url = self.endpoint.decisions_url();
        let api_key = self.endpoint.resolve_api_key();
        let resp = send_with_transient_retry(&url, || {
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(8))
                .json(body);
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            req
        })
        .await
        .map_err(|source| LlmError::Http {
            url: url.clone(),
            source,
        })?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|source| LlmError::Http { url, source })?;
        if !status.is_success() {
            return Err(LlmError::ApiStatus {
                status: status.as_u16(),
                body: raw,
            });
        }
        serde_json::from_str(&raw).map_err(|e| LlmError::Parse(e.to_string()))
    }

    async fn ask_json(&self, user_prompt: &str) -> Result<Value, LlmError> {
        let url = self.endpoint.chat_completions_url();
        let mut body = json!({
            "model": self.endpoint.model,
            "temperature": 0.0,
            "max_tokens": 48,
            "messages": [
                { "role": "user", "content": user_prompt }
            ]
        });
        if let Some(effort) = self.endpoint.reasoning_effort.as_api_str() {
            body["reasoning_effort"] = Value::String(effort.to_string());
        }
        let api_key = self.endpoint.resolve_api_key();
        let resp = send_with_transient_retry(&url, || {
            let mut req = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(8))
                .json(&body);
            if let Some(key) = &api_key {
                req = req.bearer_auth(key);
            }
            req
        })
        .await
        .map_err(|source| LlmError::Http {
            url: url.clone(),
            source,
        })?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|source| LlmError::Http { url, source })?;
        if !status.is_success() {
            return Err(LlmError::ApiStatus {
                status: status.as_u16(),
                body: raw,
            });
        }
        let parsed = parse_non_streaming_response(&raw)?;
        let text = parsed.content.unwrap_or_default();
        extract_json_object(&text)
            .ok_or_else(|| LlmError::Parse(format!("non-JSON gate reply: {text}")))
    }
}

/// Extracts `(P(escalate_planner_text) + P(escalate_planner_vision), P(ignore))` from a
/// `/v1/decisions` choice answer's `probabilities` (supporting map, object-array, or positional
/// float-array schemas).
pub(crate) fn extract_escalation_probs(
    route_ans: Option<&Value>,
    choice_values: &[&str],
) -> (Option<f64>, Option<f64>) {
    let Some(ans) = route_ans else {
        return (None, None);
    };
    let Some(probs) = ans
        .get("probabilities")
        .or_else(|| ans.get("distribution"))
        .or_else(|| ans.get("scores"))
    else {
        return (None, None);
    };

    let mut p_text: Option<f64> = None;
    let mut p_vision: Option<f64> = None;
    let mut p_ignore: Option<f64> = None;

    match probs {
        Value::Object(map) => {
            p_text = map.get("escalate_planner_text").and_then(|v| v.as_f64());
            p_vision = map.get("escalate_planner_vision").and_then(|v| v.as_f64());
            p_ignore = map.get("ignore").and_then(|v| v.as_f64());
        }
        Value::Array(arr) => {
            if arr.first().is_some_and(|v| v.is_number()) && arr.len() == choice_values.len() {
                for (name, val) in choice_values.iter().zip(arr.iter()) {
                    let Some(p) = val.as_f64() else {
                        continue;
                    };
                    match *name {
                        "escalate_planner_text" => p_text = Some(p),
                        "escalate_planner_vision" => p_vision = Some(p),
                        "ignore" => p_ignore = Some(p),
                        _ => {}
                    }
                }
            } else {
                for item in arr {
                    let name = item
                        .get("choice")
                        .or_else(|| item.get("value"))
                        .or_else(|| item.get("label"))
                        .and_then(|v| v.as_str());
                    let prob = item
                        .get("probability")
                        .or_else(|| item.get("prob"))
                        .or_else(|| item.get("score"))
                        .and_then(|v| v.as_f64());
                    if let (Some(n), Some(p)) = (name, prob) {
                        match n {
                            "escalate_planner_text" => p_text = Some(p),
                            "escalate_planner_vision" => p_vision = Some(p),
                            "ignore" => p_ignore = Some(p),
                            _ => {}
                        }
                    }
                }
            }
        }
        _ => {}
    }

    let combined = match (p_text, p_vision) {
        (Some(t), Some(v)) => Some(t + v),
        (Some(t), None) => Some(t),
        (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    (combined, p_ignore)
}

/// Pure calibrated Lightning decision threshold logic (extracted for deterministic unit testing).
#[cfg(test)]
pub(crate) fn evaluate_decisions_answer(
    transcript: &str,
    addr_prob: f64,
    choice: &str,
    choice_conf: f64,
    heard_name: bool,
    awaiting_reply: bool,
) -> SystemOneRoute {
    evaluate_decisions_answer_with_probs(
        transcript,
        "Nova",
        addr_prob,
        choice,
        choice_conf,
        None,
        None,
        heard_name,
        false,
        awaiting_reply,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_decisions_answer_with_probs(
    transcript: &str,
    assistant_name: &str,
    addr_prob: f64,
    choice: &str,
    choice_conf: f64,
    combined_escalate_prob: Option<f64>,
    ignore_prob: Option<f64>,
    heard_name: bool,
    window_open: bool,
    awaiting_reply: bool,
) -> SystemOneRoute {
    // Calibrated probability gate: strict (0.90) when cold/idle so room chatter stays ignored,
    // naturally responsive during an active conversation (0.82) or direct awaiting reply (0.72).
    let min_addr_prob = if awaiting_reply {
        0.72
    } else if window_open {
        0.82
    } else {
        0.90
    };
    if !heard_name && addr_prob < min_addr_prob {
        return SystemOneRoute::Ignore;
    }
    if choice == "ignore" {
        return SystemOneRoute::Ignore;
    }

    // Confidence floor on unsolicited cold-start escalations: blocks ambient side-questions
    // (e.g. "So can I build that tooling?" @ 0.68 where P(ignore) is high) when cold, while
    // allowing active-conversation turns (`window_open || awaiting_reply`) and split-confidence
    // real questions where probability mass is split across `escalate_planner_text` + `vision`.
    if choice.starts_with("escalate_") {
        if !heard_name && !awaiting_reply && !window_open {
            let effective_conf = combined_escalate_prob
                .map(|p| p.max(choice_conf))
                .unwrap_or(choice_conf);
            let low_ignore_high_addr = (ignore_prob.is_some_and(|ig| ig <= 0.12)
                && addr_prob >= 0.93)
                || (ignore_prob.is_some_and(|ig| ig <= 0.25) && addr_prob >= 0.94);
            let high_addr_split_fallback =
                combined_escalate_prob.is_none() && addr_prob >= 0.94 && choice_conf >= 0.35;
            if effective_conf < 0.78 && !low_ignore_high_addr && !high_addr_split_fallback {
                return SystemOneRoute::Ignore;
            }
        }
    } else if choice_conf < 0.72 {
        if heard_name || awaiting_reply || window_open || (addr_prob >= 0.91 && choice_conf >= 0.60)
        {
            return SystemOneRoute::EscalatePlannerVision;
        }
        return SystemOneRoute::Ignore;
    }

    match choice {
        "focus_personal_chrome" => SystemOneRoute::FocusPersonalChrome,
        "focus_work_chrome" => SystemOneRoute::FocusWorkChrome,
        "focus_app" => extract_known_app_name(transcript)
            .map(SystemOneRoute::FocusApp)
            .unwrap_or(SystemOneRoute::EscalatePlannerVision),
        "open_proton_mail" => SystemOneRoute::OpenProtonMail,
        "open_proton_calendar" => SystemOneRoute::OpenProtonCalendar,
        "open_gmail" => SystemOneRoute::OpenGmail,
        "open_google_calendar" => SystemOneRoute::OpenGoogleCalendar,
        "go_to_inbox" => SystemOneRoute::GoToInbox,
        "web_search" => extract_web_search_query_for(transcript, assistant_name, heard_name)
            .map(SystemOneRoute::WebSearch)
            .unwrap_or(SystemOneRoute::EscalatePlannerVision),
        "close_tab" => SystemOneRoute::CloseTab,
        "new_tab" => SystemOneRoute::NewTab,
        "switch_space" => extract_space_digit(transcript)
            .map(SystemOneRoute::SwitchSpace)
            .unwrap_or(SystemOneRoute::EscalatePlannerVision),
        "move_to_space" => extract_space_digit(transcript)
            .map(SystemOneRoute::MoveToSpace)
            .unwrap_or(SystemOneRoute::EscalatePlannerVision),
        "toggle_fullscreen" => SystemOneRoute::ToggleFullscreen,
        "presence_check" => SystemOneRoute::PresenceCheck,
        "escalate_planner_text" => SystemOneRoute::EscalatePlannerText,
        _ => SystemOneRoute::EscalatePlannerVision,
    }
}

fn extract_json_object(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

fn parse_xy_from_text(text: &str) -> Option<(f64, f64)> {
    if let Some(v) = extract_json_object(text)
        && let (Some(x), Some(y)) = (
            v.get("x").and_then(|n| n.as_f64()),
            v.get("y").and_then(|n| n.as_f64()),
        )
    {
        return Some((x, y));
    }
    let nums: Vec<f64> = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() >= 2 {
        Some((nums[0], nums[1]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_streamed_tool_call_chunks() {
        let lines = [
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"click","arguments":"{\"x\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"640,\"y\":400}"}}]}}]}"#,
            "data: [DONE]",
        ];
        let mut acc = SseAccumulator::default();
        for line in lines {
            acc.feed_line(line).unwrap();
        }
        let resp = acc.finish();
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "call_1");
        assert_eq!(resp.tool_calls[0].name, "click");
        assert_eq!(resp.tool_calls[0].arguments, r#"{"x":640,"y":400}"#);
    }

    #[test]
    fn byte_buffered_sse_preserves_multibyte_utf8_across_tcp_splits() {
        // Em-dash '—' is 3 UTF-8 bytes: [0xE2, 0x80, 0x94]. Split it right in the middle!
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"Done — archived 4 emails.\"}}]}\n\ndata: [DONE]\n";
        let bytes = payload.as_bytes();
        let dash_pos = payload.find('—').expect("em-dash present");

        let mut acc = SseAccumulator::default();
        // Cut after first byte of '—' (dash_pos + 1), then after second byte (dash_pos + 2), then rest.
        acc.feed_bytes(&bytes[..dash_pos + 1]).unwrap();
        acc.feed_bytes(&bytes[dash_pos + 1..dash_pos + 2]).unwrap();
        acc.feed_bytes(&bytes[dash_pos + 2..]).unwrap();
        acc.finish_bytes().unwrap();

        let resp = acc.finish();
        assert_eq!(resp.content.as_deref(), Some("Done — archived 4 emails."));
    }

    #[test]
    fn lightning_gate_enforces_confidence_floor_on_unsolicited_escalations() {
        // Ambient chatter questions with choice_conf < 0.78 must be Ignored when !heard_name && !awaiting_reply.
        assert_eq!(
            evaluate_decisions_answer(
                "So can I build that tooling?",
                0.92,
                "escalate_planner_text",
                0.68,
                false,
                false
            ),
            SystemOneRoute::Ignore
        );
        assert_eq!(
            evaluate_decisions_answer(
                "And so which campaign?",
                0.91,
                "escalate_planner_vision",
                0.73,
                false,
                false
            ),
            SystemOneRoute::Ignore
        );
        // Same confidence PASSES when assistant name was heard or assistant was awaiting a reply.
        assert_eq!(
            evaluate_decisions_answer(
                "Nova, can I build that tooling?",
                0.92,
                "escalate_planner_text",
                0.68,
                true,
                false
            ),
            SystemOneRoute::EscalatePlannerText
        );
        assert_eq!(
            evaluate_decisions_answer(
                "The Acme launch campaign",
                0.85,
                "escalate_planner_vision",
                0.70,
                false,
                true
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        // High-confidence unsolicited escalation (>= 0.78) still passes.
        assert_eq!(
            evaluate_decisions_answer(
                "Archive those 3 USPS emails",
                0.94,
                "escalate_planner_vision",
                0.84,
                false,
                false
            ),
            SystemOneRoute::EscalatePlannerVision
        );
    }

    #[test]
    fn mode_switches_tool_schema_when_grounder_enabled() {
        let allow = vec!["rex".to_string(), "things".to_string()];
        let coord_tools = tool_definitions(false, false, CoordinateSpace::Pixels, &allow);
        let click_coord = &coord_tools[0]["function"]["parameters"]["required"];
        assert_eq!(click_coord, &json!(["x", "y"]));

        let grounder_tools = tool_definitions(true, true, CoordinateSpace::Norm1000, &allow);
        let click_target = &grounder_tools[0]["function"]["parameters"]["required"];
        assert_eq!(click_target, &json!(["target"]));
        assert!(
            grounder_tools
                .iter()
                .any(|t| t["function"]["name"] == "cua_computer"),
            "expected cua_computer tool when cua_driver_enabled=true"
        );
    }

    #[test]
    fn maps_pixels_and_norm1000_to_unit_square() {
        let (nx, ny) = model_point_to_norm(640.0, 400.0, CoordinateSpace::Pixels, 1280, 800);
        assert!((nx - 0.5).abs() < 1e-6);
        assert!((ny - 0.5).abs() < 1e-6);

        let (nx2, ny2) = model_point_to_norm(250.0, 750.0, CoordinateSpace::Norm1000, 1280, 800);
        assert!((nx2 - 0.25).abs() < 1e-6);
        assert!((ny2 - 0.75).abs() < 1e-6);
    }

    #[test]
    fn parses_grounder_and_gate_outputs() {
        assert_eq!(
            parse_xy_from_text(r#"{"x": 420, "y": 180}"#),
            Some((420.0, 180.0))
        );
        assert_eq!(parse_xy_from_text("point(512, 340)"), Some((512.0, 340.0)));
        let gate = extract_json_object("Sure: {\"addressed\": true}\n").unwrap();
        assert_eq!(gate["addressed"], true);
        // Reversed braces must return None without panicking on slice indices.
        assert_eq!(extract_json_object("} before {"), None);
        assert_eq!(extract_json_object("}{"), None);
    }

    #[test]
    fn lightning_split_confidence_escalates_compound_questions_while_rejecting_chatter() {
        // Live repro from #12 P0 #3: probability split between escalate_planner_text & vision.
        let ans_obj = json!({
            "choice": "escalate_planner_text",
            "confidence": 0.404,
            "probabilities": {
                "ignore": 0.02,
                "escalate_planner_text": 0.404,
                "escalate_planner_vision": 0.402
            }
        });
        let (comb, ig) = extract_escalation_probs(Some(&ans_obj), &[]);
        assert!((comb.unwrap() - 0.806).abs() < 1e-6);
        assert!((ig.unwrap() - 0.02).abs() < 1e-6);
        assert_eq!(
            evaluate_decisions_answer_with_probs(
                "How many tabs do I have open? Any duplicates I should close?",
                "Nova",
                0.951,
                "escalate_planner_text",
                0.404,
                comb,
                ig,
                false,
                false,
                false,
            ),
            SystemOneRoute::EscalatePlannerText
        );

        // Object-array probabilities schema also works.
        let ans_arr = json!({
            "choice": "escalate_planner_text",
            "confidence": 0.404,
            "probabilities": [
                {"choice": "ignore", "probability": 0.03},
                {"choice": "escalate_planner_text", "probability": 0.404},
                {"choice": "escalate_planner_vision", "probability": 0.410}
            ]
        });
        let (comb_arr, ig_arr) = extract_escalation_probs(Some(&ans_arr), &[]);
        assert!((comb_arr.unwrap() - 0.814).abs() < 1e-6);
        assert!((ig_arr.unwrap() - 0.03).abs() < 1e-6);

        // Low-confidence chatter with high P(ignore) MUST STILL be rejected.
        let chatter_ans = json!({
            "choice": "escalate_planner_text",
            "confidence": 0.68,
            "probabilities": {
                "ignore": 0.28,
                "escalate_planner_text": 0.68,
                "escalate_planner_vision": 0.02
            }
        });
        let (c_comb, c_ig) = extract_escalation_probs(Some(&chatter_ans), &[]);
        assert_eq!(
            evaluate_decisions_answer_with_probs(
                "So can I build that tooling?",
                "Nova",
                0.92,
                "escalate_planner_text",
                0.68,
                c_comb,
                c_ig,
                false,
                false,
                false,
            ),
            SystemOneRoute::Ignore
        );

        // Same natural follow-up PASSES during an active conversation window (`window_open=true`).
        assert_eq!(
            evaluate_decisions_answer_with_probs(
                "Load the billing email",
                "Nova",
                0.85,
                "escalate_planner_vision",
                0.70,
                Some(0.70),
                Some(0.18),
                false,
                true,
                false,
            ),
            SystemOneRoute::EscalatePlannerVision
        );
    }
}
