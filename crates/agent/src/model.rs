mod anthropic;
mod openai;
mod openrouter;

use crate::auth::{AuthError, classify_transport_error};
use crate::session::{Config, Provider, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const BODY_BYTES_MAX: u64 = 10 * 1024 * 1024;

pub(super) const REJECTION_TYPES: [&str; 2] = ["invalid_request", "invalid_request_error"];
pub(super) const REJECTION_CODES: [&str; 7] = [
    "invalid_request",
    "invalid_request_error",
    "context_length_exceeded",
    "invalid_prompt",
    "string_above_max_length",
    "content_policy_violation",
    "cyber_policy",
];
pub(super) const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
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

pub enum ToolArguments {
    JsonString(String),
    JsonValue(Value),
}

pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: ToolArguments,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryKind {
    Transient,
    Refused,
}

pub struct RetryFailure {
    pub kind: RetryKind,
    pub reason: String,
    pub retry_after_seconds: Option<u64>,
    pub usage: Option<Usage>,
    pub seconds: f64,
}

pub enum Failure {
    UsageLimit(String),
    Rejected(String),
    Connection(String),
    Retry(RetryFailure),
    Fatal(String),
}

impl Failure {
    pub fn retry(reason: impl Into<String>) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds: None,
            usage: None,
            seconds: 0.0,
        })
    }

    pub fn retry_after(reason: impl Into<String>, retry_after_seconds: Option<u64>) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds,
            usage: None,
            seconds: 0.0,
        })
    }

    pub fn retry_billed(reason: impl Into<String>, usage: Option<Usage>, seconds: f64) -> Self {
        Failure::Retry(RetryFailure {
            kind: RetryKind::Transient,
            reason: reason.into(),
            retry_after_seconds: None,
            usage,
            seconds,
        })
    }

    pub fn refused(reason: impl Into<String>, usage: Option<Usage>, seconds: f64) -> Self {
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

pub(super) fn usage_limit(received: &str, holders: &[&Value]) -> Failure {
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

pub fn transport_failure(what: &str, error: ureq::Error) -> Failure {
    Failure::from(classify_transport_error(what, error))
}

pub(super) enum ReplyEncoding {
    Sse,
    Json,
}

pub(super) fn reply_encoding(
    response: &ureq::http::Response<ureq::Body>,
) -> Result<ReplyEncoding, Failure> {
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

pub(super) fn parse_retry_after_seconds(
    response: &ureq::http::Response<ureq::Body>,
) -> Option<u64> {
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

pub(super) fn request_url(target: &Target, api_base: &str, suffix: &str) -> String {
    match target {
        Target::Direct { .. } => format!("{}{suffix}", api_base.trim_end_matches('/')),
        Target::Proxy { base_url } => format!("{base_url}{suffix}"),
    }
}

pub(super) fn proxy_error_kind(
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

pub(super) fn proxy_error_failure(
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

pub(super) fn build_post(
    http: &ureq::Agent,
    url: &str,
    timeout: Option<Duration>,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    match timeout.filter(|limit| duration_fits_instant(*limit)) {
        Some(limit) => http.post(url).config().timeout_global(Some(limit)).build(),
        None => http.post(url),
    }
}

pub(super) fn read_body_lossy(mut body: ureq::Body, what: &str) -> Result<String, Failure> {
    let bytes = body
        .with_config()
        .limit(BODY_BYTES_MAX)
        .read_to_vec()
        .map_err(|error| transport_failure(what, error))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn read_body_utf8(mut body: ureq::Body, what: &str) -> Result<String, Failure> {
    let bytes = body
        .with_config()
        .limit(BODY_BYTES_MAX)
        .read_to_vec()
        .map_err(|error| transport_failure(what, error))?;
    String::from_utf8(bytes)
        .map_err(|error| Failure::retry(format!("the reply was not UTF-8: {error}")))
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

pub fn tool_calls(provider: Provider, items: &[Value]) -> Vec<ToolCall> {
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
