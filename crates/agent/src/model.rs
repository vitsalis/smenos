mod anthropic;
mod openai;
mod openrouter;

pub use anthropic::AnthropicUsage;

use crate::auth::{AuthError, classify_transport_error};
use crate::session::{Config, Provider, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

const STREAM_WALL_CLOCK_MULTIPLIER: u32 = 4;

const BODY_BYTES_MAX: u64 = 10 * 1024 * 1024;
const ANTHROPIC_VERSION: &str = "2023-06-01";
const REJECTION_TYPES: [&str; 2] = ["invalid_request", "invalid_request_error"];
const REJECTION_CODES: [&str; 7] = [
    "invalid_request",
    "invalid_request_error",
    "context_length_exceeded",
    "invalid_prompt",
    "string_above_max_length",
    "content_policy_violation",
    "cyber_policy",
];
const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
const PROXY_ERROR_HEADER: &str = "x-smenos-proxy-error";

pub enum Target<'a> {
    Direct { token: &'a str },
    Proxy { base_url: &'a str },
}

pub struct ToolSpec<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub schema: Value,
}

pub struct Request<'a> {
    pub provider: Provider,
    pub api_base: &'a str,
    pub model: &'a str,
    pub reasoning_effort: &'a str,
    pub max_output_tokens: Option<u64>,
    pub timeout: Option<Duration>,
    pub system_prompt: &'a str,
    pub items: &'a [Value],
    pub tool: Option<ToolSpec<'a>>,
    pub session_id: Option<&'a str>,
}

pub(crate) fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
}

pub struct Reply {
    pub items: Vec<Value>,
    pub usage: Usage,
    pub seconds: f64,
    pub incomplete: Option<Value>,
}

pub(crate) enum ToolArguments {
    JsonString(String),
    JsonValue(Value),
}

pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: ToolArguments,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryKind {
    Transient,
    Refused,
}

pub struct RetryFailure {
    pub(crate) kind: RetryKind,
    pub reason: String,
    pub(crate) retry_after_seconds: Option<u64>,
    pub usage: Option<Usage>,
    pub(crate) seconds: f64,
}

pub enum Failure {
    UsageLimit(String),
    Rejected(String),
    Connection(String),
    Retry(RetryFailure),
    Fatal(String),
}

impl Failure {
    pub(crate) fn retry(reason: impl Into<String>) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds: None,
            usage: None,
            seconds: 0.0,
        })
    }

    pub(crate) fn retry_after(reason: impl Into<String>, retry_after_seconds: Option<u64>) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds,
            usage: None,
            seconds: 0.0,
        })
    }

    pub(crate) fn retry_billed(
        reason: impl Into<String>,
        usage: Option<Usage>,
        seconds: f64,
    ) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds: None,
            usage,
            seconds,
        })
    }

    pub(crate) fn refused(reason: impl Into<String>, usage: Option<Usage>, seconds: f64) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Refused,
            reason: reason.into(),
            retry_after_seconds: None,
            usage,
            seconds,
        })
    }
}

impl From<AuthError> for Failure {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Connection(reason) => Failure::Connection(reason),
            AuthError::Retry(reason) => Failure::retry(reason),
            AuthError::Fatal(reason) => Failure::Fatal(reason),
        }
    }
}

fn holder_has_usage_limit(holder: &Value) -> bool {
    let error = &holder["error"];
    holder["code"].as_str() == Some(USAGE_LIMIT_CODE)
        || error["code"].as_str() == Some(USAGE_LIMIT_CODE)
        || error["type"].as_str() == Some(USAGE_LIMIT_CODE)
        || holder["message"]
            .as_str()
            .is_some_and(|msg| msg.contains(USAGE_LIMIT_CODE))
        || error["message"]
            .as_str()
            .is_some_and(|msg| msg.contains(USAGE_LIMIT_CODE))
}

fn holder_is_rejected(holder: &Value) -> bool {
    let error = &holder["error"];
    let kind = error["type"].as_str();
    let code_str = error["code"].as_str().or_else(|| holder["code"].as_str());
    let code_u64 = error["code"].as_u64().or_else(|| holder["code"].as_u64());
    kind.is_some_and(|kind| REJECTION_TYPES.contains(&kind))
        || code_str.is_some_and(|code| {
            REJECTION_CODES.contains(&code) || matches!(code, "400" | "413" | "422")
        })
        || matches!(code_u64, Some(400 | 413 | 422))
}

fn holder_is_fatal(holder: &Value) -> bool {
    let error = &holder["error"];
    let kind = error["type"].as_str();
    let code_str = error["code"].as_str().or_else(|| holder["code"].as_str());
    let code_u64 = error["code"].as_u64().or_else(|| holder["code"].as_u64());
    matches!(
        kind,
        Some("authentication_error" | "permission_error" | "not_found_error")
    ) || matches!(
        code_str,
        Some("invalid_api_key" | "model_not_found" | "401" | "403" | "404")
    ) || matches!(code_u64, Some(401 | 403 | 404))
}

fn usage_limit(received: &str, holders: &[&Value]) -> Failure {
    let message = holders
        .iter()
        .find_map(|holder| {
            holder["error"]["message"]
                .as_str()
                .or_else(|| holder["message"].as_str())
        })
        .unwrap_or(received);
    Failure::UsageLimit(message.to_owned())
}

pub(super) fn classify_api_error(provider: Provider, raw: &str, holders: &[&Value]) -> Failure {
    let is_usage_limit = match provider {
        Provider::OpenAiResponses => holders.iter().copied().any(holder_has_usage_limit),
        Provider::OpenRouter => holders.iter().copied().any(|holder| {
            holder["error"]["code"].as_u64() == Some(402)
                || holder["error"]["code"].as_str() == Some("402")
        }),
        Provider::Anthropic => false,
    };
    if is_usage_limit {
        usage_limit(raw, holders)
    } else if holders.iter().copied().any(holder_is_rejected) {
        Failure::Rejected(raw.to_owned())
    } else if holders.iter().copied().any(holder_is_fatal) {
        Failure::Fatal(format!("the model API reported {raw}"))
    } else {
        Failure::retry(format!("the model API reported {raw}"))
    }
}

fn transport_failure(what: &str, error: ureq::Error) -> Failure {
    Failure::from(classify_transport_error(what, error))
}

enum ReplyEncoding {
    Sse,
    Json,
}

fn reply_encoding(response: &ureq::http::Response<ureq::Body>) -> Result<ReplyEncoding, Failure> {
    let Some(header) = response.headers().get("content-type") else {
        return Ok(ReplyEncoding::Sse);
    };
    let raw = header.to_str().unwrap_or("");
    let lower = raw.to_ascii_lowercase();
    if lower.contains("text/event-stream") {
        Ok(ReplyEncoding::Sse)
    } else if lower.contains("application/json") {
        Ok(ReplyEncoding::Json)
    } else {
        Err(Failure::retry(format!(
            "the model API answered 200 with unexpected content-type {raw:?}"
        )))
    }
}

fn parse_retry_after_seconds(response: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn bash_description(config: &Config) -> String {
    format!(
        "Runs `bash -lc <command>` in the working directory with stdin closed and returns stdout and stderr together, ending with `[exit N, S s]`. Output over {} bytes is cut in the middle; the whole output is then kept in a file the result names. After timeout_seconds (default {}, maximum {}) the command and everything it started are killed and the result ends with `[killed after S s]`. To keep a long job running after the call returns, detach it: `nohup <command> > job.log 2>&1 &`, and read job.log in later calls.",
        config.bash_output_bytes_max, config.bash_timeout_seconds, config.bash_timeout_seconds_max
    )
}

fn bash_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string" },
            "timeout_seconds": { "type": "integer" },
        },
        "required": ["command"],
        "additionalProperties": false,
    })
}

fn request_url(target: &Target, api_base: &str, suffix: &str) -> String {
    match target {
        Target::Direct { .. } => format!("{}{suffix}", api_base.trim_end_matches('/')),
        Target::Proxy { base_url } => format!("{base_url}{suffix}"),
    }
}

fn proxy_error_kind(
    target: &Target,
    response: &ureq::http::Response<ureq::Body>,
) -> Option<String> {
    if !matches!(target, Target::Proxy { .. }) {
        return None;
    }
    response
        .headers()
        .get(PROXY_ERROR_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
}

fn proxy_error_failure(
    kind: Option<&str>,
    status: u16,
    body: &str,
    retry_after: Option<u64>,
) -> Option<Failure> {
    let message = if body.trim().is_empty() {
        format!("the host proxy answered {status}")
    } else {
        body.to_owned()
    };
    match kind {
        Some("connection") => Some(Failure::Connection(message)),
        Some("retry") => Some(Failure::retry_after(message, retry_after)),
        Some("fatal") => Some(Failure::Fatal(message)),
        _ => None,
    }
}

fn duration_fits_instant(duration: Duration) -> bool {
    Instant::now()
        .checked_add(duration)
        .and_then(|deadline| deadline.checked_add(duration))
        .is_some()
}

struct DeadlineReader<R> {
    inner: R,
    deadline: Option<Instant>,
}

impl<R> DeadlineReader<R> {
    fn new(inner: R, started: Instant, timeout: Option<Duration>) -> Self {
        let deadline = timeout.and_then(|idle| {
            started.checked_add(idle.saturating_mul(STREAM_WALL_CLOCK_MULTIPLIER))
        });
        Self { inner, deadline }
    }
}

impl<R: std::io::Read> std::io::Read for DeadlineReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the model stream exceeded its wall-clock limit",
            ));
        }
        self.inner.read(buf)
    }
}

fn build_post(
    http: &ureq::Agent,
    url: &str,
    timeout: Option<Duration>,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    match timeout.filter(|limit| duration_fits_instant(*limit)) {
        Some(limit) => http
            .post(url)
            .config()
            .timeout_resolve(Some(limit))
            .timeout_connect(Some(limit))
            .timeout_send_request(Some(limit))
            .timeout_send_body(Some(limit))
            .timeout_recv_response(Some(limit))
            .timeout_per_read(Some(limit))
            .timeout_per_write(Some(limit))
            .build(),
        None => http.post(url),
    }
}

fn read_body_lossy(mut body: ureq::Body, what: &str) -> Result<String, Failure> {
    let bytes = body
        .with_config()
        .limit(BODY_BYTES_MAX)
        .read_to_vec()
        .map_err(|error| transport_failure(what, error))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_body_utf8(mut body: ureq::Body, what: &str) -> Result<String, Failure> {
    let bytes = body
        .with_config()
        .limit(BODY_BYTES_MAX)
        .read_to_vec()
        .map_err(|error| transport_failure(what, error))?;
    String::from_utf8(bytes)
        .map_err(|error| Failure::retry(format!("the reply was not UTF-8: {error}")))
}

pub(super) enum ModelResponse {
    Json(String),
    Sse(ureq::Body),
}

pub(super) fn send_model_request(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: &Target<'_>,
    body: Value,
) -> Result<(ModelResponse, Instant), Failure> {
    let url = request_url(target, request.api_base, request.provider.endpoint_path());
    let started = Instant::now();
    let mut http_request = build_post(http, &url, request.timeout)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    match request.provider {
        Provider::OpenAiResponses => {
            if let Some(session_id) = request.session_id {
                http_request = http_request.header("session_id", session_id);
            }
            if let Target::Direct { token } = target {
                http_request = http_request.header("Authorization", format!("Bearer {token}"));
            }
        }
        Provider::Anthropic => {
            http_request = http_request.header("anthropic-version", ANTHROPIC_VERSION);
            if let Target::Direct { token } = target {
                http_request = http_request.header("x-api-key", *token);
            }
        }
        Provider::OpenRouter => {
            if let Target::Direct { token } = target {
                http_request = http_request.header("Authorization", format!("Bearer {token}"));
            }
        }
    }
    let response = http_request
        .send(body.to_string())
        .map_err(|error| transport_failure(&format!("the request to {url} failed"), error))?;
    let status = response.status().as_u16();
    if status != 200 {
        let proxy_kind = proxy_error_kind(target, &response);
        let retry_after = parse_retry_after_seconds(&response);
        let body = read_body_lossy(
            response.into_body(),
            &format!("status {status}, body unread"),
        )?;
        if let Some(failure) =
            proxy_error_failure(proxy_kind.as_deref(), status, &body, retry_after)
        {
            return Err(failure);
        }
        let parsed = serde_json::from_str(&body).unwrap_or(Value::Null);
        match request.provider {
            Provider::OpenAiResponses => {
                let is_usage_limit = status == 402
                    || (parsed.is_object()
                        && (holder_has_usage_limit(&parsed)
                            || holder_has_usage_limit(&parsed["response"])))
                    || body.contains(USAGE_LIMIT_CODE);
                if is_usage_limit {
                    return Err(usage_limit(&body, &[&parsed, &parsed["response"]]));
                }
            }
            Provider::Anthropic => {
                if status == 402 {
                    return Err(usage_limit(&body, &[&parsed]));
                }
            }
            Provider::OpenRouter => {
                let is_usage_limit = status == 402
                    || parsed["error"]["code"].as_u64() == Some(402)
                    || parsed["error"]["code"].as_str() == Some("402");
                if is_usage_limit {
                    return Err(usage_limit(&body, &[&parsed]));
                }
            }
        }
        return Err(if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::retry_after(format!("status {status}: {body}"), retry_after)
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    let encoded = match reply_encoding(&response)? {
        ReplyEncoding::Json => ModelResponse::Json(read_body_utf8(
            response.into_body(),
            "the reply body broke",
        )?),
        ReplyEncoding::Sse => ModelResponse::Sse(response.into_body()),
    };
    Ok((encoded, started))
}

pub(super) fn read_sse_events<T>(
    body: ureq::Body,
    started: Instant,
    timeout: Option<Duration>,
    mut on_data: impl FnMut(&str, bool) -> Result<Option<T>, Failure>,
) -> Result<Option<T>, Failure> {
    let mut data = String::new();
    let reader = DeadlineReader::new(body.into_reader(), started, timeout);
    for line in BufReader::new(reader).lines() {
        let line = line.map_err(|error| transport_failure("the stream broke", error.into()))?;
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
            continue;
        }
        if !line.is_empty() || data.is_empty() {
            continue;
        }
        if let Some(done) = on_data(&data, false)? {
            return Ok(Some(done));
        }
        data.clear();
    }
    if !data.is_empty() {
        return on_data(&data, true);
    }
    Ok(None)
}

pub(super) fn parse_sse_json(data: &str, at_eof: bool) -> Result<Option<Value>, Failure> {
    match serde_json::from_str(data) {
        Ok(event) => Ok(Some(event)),
        Err(_) if at_eof => Ok(None),
        Err(error) => Err(Failure::retry(format!(
            "a stream event was not JSON: {error}"
        ))),
    }
}

pub(super) fn append_string_field(block: &mut Value, field: &str, delta: &str) {
    if let Some(fields) = block.as_object_mut() {
        match fields.get_mut(field) {
            Some(Value::String(existing)) => existing.push_str(delta),
            Some(Value::Null) | None => {
                fields.insert(field.to_owned(), Value::String(delta.to_owned()));
            }
            Some(_) => {}
        }
    }
}

pub(super) fn is_valid_json_object_str(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|parsed| parsed.is_object())
}

pub fn call_request(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: Target<'_>,
) -> Result<Reply, Failure> {
    match request.provider {
        Provider::OpenAiResponses => openai::call_openai(http, request, &target),
        Provider::Anthropic => anthropic::call_anthropic(http, request, &target),
        Provider::OpenRouter => openrouter::call_openrouter(http, request, &target),
    }
}

pub(crate) fn call(
    http: &ureq::Agent,
    session: &Session,
    target: Target<'_>,
) -> Result<Reply, Failure> {
    let description = bash_description(&session.config);
    let request = Request {
        provider: session.config.provider,
        api_base: &session.config.api_base,
        model: &session.config.model,
        reasoning_effort: &session.config.reasoning_effort,
        max_output_tokens: session.config.max_output_tokens,
        timeout: Some(Duration::from_secs(session.config.model_call_seconds_max)),
        system_prompt: &session.prompt,
        items: session.items(),
        tool: Some(ToolSpec {
            name: "bash",
            description: &description,
            schema: bash_schema(),
        }),
        session_id: Some(session.session_id()),
    };
    call_request(http, &request, target)
}

pub(crate) fn tool_calls(provider: Provider, items: &[Value]) -> Vec<ToolCall> {
    match provider {
        Provider::OpenAiResponses => items
            .iter()
            .filter(|item| item["type"] == "function_call")
            .map(|item| ToolCall {
                id: item["call_id"].as_str().unwrap_or_default().to_owned(),
                name: item["name"].as_str().unwrap_or_default().to_owned(),
                arguments: ToolArguments::JsonString(
                    item["arguments"].as_str().unwrap_or_default().to_owned(),
                ),
            })
            .collect(),
        Provider::Anthropic => items
            .iter()
            .filter(|item| item["role"] == "assistant")
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| ToolCall {
                id: block["id"].as_str().unwrap_or_default().to_owned(),
                name: block["name"].as_str().unwrap_or_default().to_owned(),
                arguments: ToolArguments::JsonValue(block["input"].clone()),
            })
            .collect(),
        Provider::OpenRouter => items
            .iter()
            .filter(|item| item["role"] == "assistant")
            .filter_map(|item| item["tool_calls"].as_array())
            .flatten()
            .map(|call| ToolCall {
                id: call["id"].as_str().unwrap_or_default().to_owned(),
                name: call["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                arguments: ToolArguments::JsonString(
                    call["function"]["arguments"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                ),
            })
            .collect(),
    }
}

pub fn reply_text(provider: Provider, items: &[Value]) -> String {
    match provider {
        Provider::OpenAiResponses => items
            .iter()
            .filter(|item| item["type"] == "message")
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter_map(|part| match part["type"].as_str() {
                Some("output_text") => part["text"].as_str(),
                Some("refusal") => part["refusal"].as_str(),
                _ => None,
            })
            .collect(),
        Provider::Anthropic => items
            .iter()
            .filter(|item| item["role"] == "assistant")
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
        Provider::OpenRouter => items
            .iter()
            .filter(|item| item["role"] == "assistant")
            .filter_map(|item| item["content"].as_str())
            .collect(),
    }
}
