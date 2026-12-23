use crate::auth::{AuthError, classify_transport_error};
use crate::session::{Config, Provider, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

const REJECTION_TYPES: [&str; 2] = ["invalid_request", "invalid_request_error"];
const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
const ANTHROPIC_VERSION: &str = "2023-06-01";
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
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

pub enum Failure {
    UsageLimit(String),
    Rejected(String),
    Connection(String),
    Retry(String),
    Fatal(String),
}

impl From<AuthError> for Failure {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Connection(reason) => Failure::Connection(reason),
            AuthError::Retry(reason) => Failure::Retry(reason),
            AuthError::Fatal(reason) => Failure::Fatal(reason),
        }
    }
}

fn usage_limit(received: &str, holders: &[&Value]) -> Failure {
    let message = holders
        .iter()
        .find_map(|holder| holder["error"]["message"].as_str())
        .unwrap_or(received);
    Failure::UsageLimit(message.to_owned())
}

pub fn transport_failure(what: &str, error: ureq::Error) -> Failure {
    Failure::from(classify_transport_error(what, error))
}

fn is_json_non_sse(response: &ureq::http::Response<ureq::Body>) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|ct| {
            let lower = ct.to_ascii_lowercase();
            lower.contains("application/json") && !lower.contains("text/event-stream")
        })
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

fn openai_request_body(request: &Request<'_>) -> Value {
    let mut body = json!({
        "model": request.model,
        "instructions": request.system_prompt,
        "input": request.items,
        "reasoning": { "effort": request.reasoning_effort },
        "store": false,
        "stream": true,
    });
    if let Some(tool) = &request.tool {
        body["tools"] = json!([{
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.schema,
            "strict": false,
        }]);
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["parallel_tool_calls"] = json!(false);
    }
    if let Some(session_id) = request.session_id {
        body["prompt_cache_key"] = json!(session_id);
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body["max_output_tokens"] = json!(max_output_tokens);
    }
    body
}

fn content_blocks(content: &Value) -> Option<Vec<Value>> {
    match content {
        Value::Array(blocks) => Some(blocks.clone()),
        Value::String(text) => Some(vec![json!({ "type": "text", "text": text })]),
        _ => None,
    }
}

fn anthropic_messages(items: &[Value]) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        let Some(role) = item["role"].as_str() else {
            messages.push(item.clone());
            continue;
        };
        let Some(blocks) = content_blocks(&item["content"]) else {
            messages.push(item.clone());
            continue;
        };
        if let Some(previous) = messages.last_mut()
            && previous["role"].as_str() == Some(role)
            && let Some(previous_blocks) = previous.get_mut("content").and_then(Value::as_array_mut)
        {
            previous_blocks.extend(blocks);
            continue;
        }
        messages.push(json!({ "role": role, "content": blocks }));
    }
    messages
}

fn anthropic_request_body(request: &Request<'_>) -> Value {
    let Some(max_tokens) = request.max_output_tokens else {
        unreachable!("max_output_tokens was validated for anthropic");
    };
    let mut body = json!({
        "model": request.model,
        "max_tokens": max_tokens,
        "messages": anthropic_messages(request.items),
        "cache_control": { "type": "ephemeral" },
        "stream": true,
    });
    if let Some(tool) = &request.tool {
        body["tools"] = json!([{
            "name": tool.name,
            "description": tool.description,
            "input_schema": tool.schema,
        }]);
        body["tool_choice"] = json!({
            "type": "auto",
            "disable_parallel_tool_use": true,
        });
    }
    if !request.system_prompt.is_empty() {
        body["system"] = json!([{ "type": "text", "text": request.system_prompt }]);
    }
    if matches!(request.reasoning_effort, "none" | "off") {
        body["thinking"] = json!({ "type": "disabled" });
    } else {
        body["thinking"] = json!({ "type": "adaptive" });
        body["output_config"] = json!({ "effort": request.reasoning_effort });
    }
    body
}

fn openrouter_request_body(request: &Request<'_>) -> Value {
    let mut messages = Vec::with_capacity(request.items.len() + 1);
    if !request.system_prompt.is_empty() {
        messages.push(json!({ "role": "system", "content": request.system_prompt }));
    }
    messages.extend(request.items.iter().cloned());
    let reasoning_effort = match request.reasoning_effort {
        "none" | "off" => "none",
        effort => effort,
    };
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "reasoning": { "effort": reasoning_effort },
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(tool) = &request.tool {
        body["tools"] = json!([{
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.schema,
            },
        }]);
        body["parallel_tool_calls"] = json!(false);
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body["max_tokens"] = json!(max_output_tokens);
    }
    body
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

fn proxy_error_failure(kind: Option<&str>, status: u16, body: &str) -> Option<Failure> {
    let message = if body.trim().is_empty() {
        format!("the host proxy answered {status}")
    } else {
        body.to_owned()
    };
    match kind {
        Some("connection") => Some(Failure::Connection(message)),
        Some("retry") => Some(Failure::Retry(message)),
        Some("fatal") => Some(Failure::Fatal(message)),
        _ => None,
    }
}

pub fn call_request(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: Target<'_>,
) -> Result<Reply, Failure> {
    match request.provider {
        Provider::OpenAiResponses => call_openai(http, request, &target),
        Provider::Anthropic => call_anthropic(http, request, &target),
        Provider::OpenRouter => call_openrouter(http, request, &target),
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

fn openai_trim_items(items: &mut Vec<Value>) {
    let has_calls = !tool_calls(Provider::OpenAiResponses, items).is_empty();
    let has_text = !reply_text(Provider::OpenAiResponses, items)
        .trim()
        .is_empty();
    if !has_calls && !has_text {
        items.clear();
        return;
    }
    while items.last().is_some_and(|item| item["type"] == "reasoning") {
        items.pop();
    }
}

fn openai_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::Retry(format!("the reply was not JSON: {error}")))?;
    if body.contains(USAGE_LIMIT_CODE) {
        return Err(usage_limit(body, &[&parsed]));
    }
    let mut items = Vec::new();
    if let Some(output) = parsed["output"].as_array() {
        for raw_item in output {
            let mut item = raw_item.clone();
            if let Some(fields) = item.as_object_mut() {
                fields.remove("id");
            }
            items.push(item);
        }
    }
    if items.is_empty()
        && let Some(text) = parsed["output_text"].as_str()
        && !text.is_empty()
    {
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }],
        }));
    }
    let incomplete =
        (parsed["status"] == "incomplete").then(|| parsed["incomplete_details"].clone());
    if incomplete.is_some() {
        items.retain(|item| item["status"] != "incomplete");
    }
    openai_trim_items(&mut items);
    Ok(Reply {
        items,
        usage: openai_usage(&parsed["usage"])?,
        seconds: started.elapsed().as_secs_f64(),
        incomplete,
    })
}

fn build_post(
    http: &ureq::Agent,
    url: &str,
    timeout: Option<Duration>,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    match timeout {
        Some(limit) => http.post(url).config().timeout_global(Some(limit)).build(),
        None => http.post(url),
    }
}

fn call_openai(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: &Target<'_>,
) -> Result<Reply, Failure> {
    let url = request_url(target, request.api_base, "/responses");
    let started = Instant::now();
    let mut http_request = build_post(http, &url, request.timeout)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if let Some(session_id) = request.session_id {
        http_request = http_request.header("session_id", session_id);
    }
    if let Target::Direct { token } = target {
        http_request = http_request.header("Authorization", format!("Bearer {token}"));
    }
    let response = http_request
        .send(openai_request_body(request).to_string())
        .map_err(|error| transport_failure(&format!("the request to {url} failed"), error))?;
    let status = response.status().as_u16();
    if status != 200 {
        let proxy_kind = proxy_error_kind(target, &response);
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure(&format!("status {status}, body unread"), error))?;
        if let Some(failure) = proxy_error_failure(proxy_kind.as_deref(), status, &body) {
            return Err(failure);
        }
        return Err(if body.contains(USAGE_LIMIT_CODE) {
            let answer = serde_json::from_str(&body).unwrap_or(Value::Null);
            usage_limit(&body, &[&answer])
        } else if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::Retry(format!("status {status}: {body}"))
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    if is_json_non_sse(&response) {
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure("the reply body broke", error))?;
        return openai_json_reply(&body, started);
    }
    let mut items = Vec::new();
    let mut delta_text = String::new();
    let mut data = String::new();
    for line in BufReader::new(response.into_body().into_reader()).lines() {
        let line = line.map_err(|error| transport_failure("the stream broke", error.into()))?;
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
            continue;
        }
        if !line.is_empty() || data.is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(&data)
            .map_err(|error| Failure::Retry(format!("a stream event was not JSON: {error}")))?;
        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                if let Some(delta) = event["delta"].as_str() {
                    delta_text.push_str(delta);
                }
            }
            Some("response.output_item.done") => {
                let mut item = event["item"].clone();
                if let Some(fields) = item.as_object_mut() {
                    fields.remove("id");
                }
                items.push(item);
            }
            Some("response.completed") => {
                if items.is_empty()
                    && let Some(resp_items) = event["response"]["output"].as_array()
                {
                    for raw_item in resp_items {
                        let mut item = raw_item.clone();
                        if let Some(fields) = item.as_object_mut() {
                            fields.remove("id");
                        }
                        items.push(item);
                    }
                }
                if items.is_empty() && !delta_text.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": delta_text }],
                    }));
                }
                openai_trim_items(&mut items);
                return Ok(Reply {
                    items,
                    usage: openai_usage(&event["response"]["usage"])?,
                    seconds: started.elapsed().as_secs_f64(),
                    incomplete: None,
                });
            }
            Some("response.incomplete") => {
                if items.is_empty()
                    && let Some(resp_items) = event["response"]["output"].as_array()
                {
                    for raw_item in resp_items {
                        let mut item = raw_item.clone();
                        if let Some(fields) = item.as_object_mut() {
                            fields.remove("id");
                        }
                        items.push(item);
                    }
                }
                items.retain(|item| item["status"] != "incomplete");
                openai_trim_items(&mut items);
                return Ok(Reply {
                    items,
                    usage: openai_usage(&event["response"]["usage"])?,
                    seconds: started.elapsed().as_secs_f64(),
                    incomplete: Some(event["response"]["incomplete_details"].clone()),
                });
            }
            Some("response.failed" | "error") => {
                return Err(if data.contains(USAGE_LIMIT_CODE) {
                    usage_limit(&data, &[&event, &event["response"]])
                } else if [&event, &event["response"]].iter().any(|holder| {
                    holder["error"]["type"]
                        .as_str()
                        .is_some_and(|kind| REJECTION_TYPES.contains(&kind))
                }) {
                    Failure::Rejected(data)
                } else if [&event, &event["response"]].iter().any(|holder| {
                    matches!(
                        holder["error"]["type"].as_str(),
                        Some("authentication_error" | "permission_error" | "not_found_error")
                    ) || matches!(
                        holder["error"]["code"].as_str(),
                        Some("invalid_api_key" | "model_not_found")
                    )
                }) {
                    Failure::Fatal(format!("the model API reported {data}"))
                } else {
                    Failure::Retry(format!("the model API reported {data}"))
                });
            }
            _ => {}
        }
        data.clear();
    }
    Err(Failure::Connection(
        "the stream ended before response.completed".to_owned(),
    ))
}

struct AnthropicBlock {
    value: Value,
    partial_json: String,
    stopped: bool,
    invalid_input: bool,
}

#[derive(Default)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: Option<u64>,
}

impl AnthropicUsage {
    fn update(&mut self, raw: &Value) {
        if let Some(value) = raw["input_tokens"].as_u64() {
            self.input_tokens = Some(value);
        }
        if let Some(value) = raw["cache_creation_input_tokens"].as_u64() {
            self.cache_creation_input_tokens = value;
        }
        if let Some(value) = raw["cache_read_input_tokens"].as_u64() {
            self.cache_read_input_tokens = value;
        }
        if let Some(value) = raw["output_tokens"].as_u64() {
            self.output_tokens = Some(value);
        }
    }

    fn finish(self) -> Result<Usage, Failure> {
        let (Some(uncached), Some(output_tokens)) = (self.input_tokens, self.output_tokens) else {
            return Err(Failure::Fatal(
                "the reply carried incomplete usage counts".to_owned(),
            ));
        };
        let input_tokens = uncached
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens);
        Ok(Usage {
            input_tokens,
            cached_input_tokens: self.cache_read_input_tokens,
            output_tokens,
        })
    }
}

fn append_string_field(block: &mut Value, field: &str, delta: &str) {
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

fn anthropic_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::Retry(format!("the reply was not JSON: {error}")))?;
    if parsed["type"] == "error" {
        let kind = parsed["error"]["type"].as_str();
        return Err(
            if kind.is_some_and(|kind| REJECTION_TYPES.contains(&kind)) {
                Failure::Rejected(body.to_owned())
            } else if matches!(
                kind,
                Some("authentication_error" | "permission_error" | "not_found_error")
            ) {
                Failure::Fatal(format!("the model API reported {body}"))
            } else {
                Failure::Retry(format!("the model API reported {body}"))
            },
        );
    }
    let incomplete = match parsed["stop_reason"].as_str() {
        Some(reason @ ("max_tokens" | "model_context_window_exceeded" | "pause_turn")) => {
            Some(json!({ "reason": reason }))
        }
        _ => None,
    };
    let mut usage = AnthropicUsage::default();
    usage.update(&parsed["usage"]);
    let usage = usage.finish()?;
    let items = match parsed["content"].as_array() {
        Some(blocks) if !blocks.is_empty() => {
            vec![json!({ "role": "assistant", "content": blocks })]
        }
        _ => Vec::new(),
    };
    Ok(Reply {
        items,
        usage,
        seconds: started.elapsed().as_secs_f64(),
        incomplete,
    })
}

fn call_anthropic(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: &Target<'_>,
) -> Result<Reply, Failure> {
    let url = request_url(target, request.api_base, "/messages");
    let started = Instant::now();
    let mut http_request = build_post(http, &url, request.timeout)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if let Target::Direct { token } = target {
        http_request = http_request.header("x-api-key", *token);
    }
    let response = http_request
        .send(anthropic_request_body(request).to_string())
        .map_err(|error| transport_failure(&format!("the request to {url} failed"), error))?;
    let status = response.status().as_u16();
    if status != 200 {
        let proxy_kind = proxy_error_kind(target, &response);
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure(&format!("status {status}, body unread"), error))?;
        if let Some(failure) = proxy_error_failure(proxy_kind.as_deref(), status, &body) {
            return Err(failure);
        }
        return Err(if status == 402 {
            let answer = serde_json::from_str(&body).unwrap_or(Value::Null);
            usage_limit(&body, &[&answer])
        } else if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::Retry(format!("status {status}: {body}"))
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    if is_json_non_sse(&response) {
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure("the reply body broke", error))?;
        return anthropic_json_reply(&body, started);
    }
    let mut blocks: BTreeMap<usize, AnthropicBlock> = BTreeMap::new();
    let mut usage = AnthropicUsage::default();
    let mut stop_reason: Option<String> = None;
    let mut saw_message_delta = false;
    let mut data = String::new();
    for line in BufReader::new(response.into_body().into_reader()).lines() {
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
        let event: Value = serde_json::from_str(&data)
            .map_err(|error| Failure::Retry(format!("a stream event was not JSON: {error}")))?;
        match event["type"].as_str() {
            Some("message_start") => {
                usage.update(&event["message"]["usage"]);
            }
            Some("content_block_start") => {
                if let Some(index) = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                {
                    blocks.insert(
                        index,
                        AnthropicBlock {
                            value: event["content_block"].clone(),
                            partial_json: String::new(),
                            stopped: false,
                            invalid_input: false,
                        },
                    );
                }
            }
            Some("content_block_delta") => {
                if let Some(index) = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    && let Some(block) = blocks.get_mut(&index)
                {
                    match event["delta"]["type"].as_str() {
                        Some("text_delta") => {
                            if let Some(text) = event["delta"]["text"].as_str() {
                                append_string_field(&mut block.value, "text", text);
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(thinking) = event["delta"]["thinking"].as_str() {
                                append_string_field(&mut block.value, "thinking", thinking);
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(signature) = event["delta"]["signature"].as_str() {
                                append_string_field(&mut block.value, "signature", signature);
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(partial) = event["delta"]["partial_json"].as_str() {
                                block.partial_json.push_str(partial);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("content_block_stop") => {
                if let Some(index) = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    && let Some(block) = blocks.get_mut(&index)
                {
                    block.stopped = true;
                    if block.value["type"] == "tool_use" {
                        if !block.partial_json.is_empty() {
                            match serde_json::from_str::<Value>(&block.partial_json) {
                                Ok(parsed) if parsed.is_object() => {
                                    block.value["input"] = parsed;
                                }
                                Ok(_) | Err(_) => {
                                    block.invalid_input = true;
                                }
                            }
                        } else if !block.value["input"].is_object() {
                            block.invalid_input = true;
                        }
                    }
                }
            }
            Some("message_delta") => {
                saw_message_delta = true;
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    stop_reason = Some(reason.to_owned());
                }
                usage.update(&event["usage"]);
            }
            Some("message_stop") => {
                if !saw_message_delta {
                    return Err(Failure::Connection(
                        "the stream ended before message_delta".to_owned(),
                    ));
                }
                let incomplete = match stop_reason.as_deref() {
                    Some(
                        reason @ ("max_tokens" | "model_context_window_exceeded" | "pause_turn"),
                    ) => Some(json!({ "reason": reason })),
                    _ => None,
                };
                let mut content = Vec::with_capacity(blocks.len());
                for (_, block) in blocks {
                    if !block.stopped {
                        if incomplete.is_some() {
                            continue;
                        }
                        return Err(Failure::Connection(
                            "a content block ended before content_block_stop".to_owned(),
                        ));
                    }
                    if block.invalid_input {
                        if incomplete.is_some() {
                            continue;
                        }
                        return Err(Failure::Retry(
                            "a tool_use block carried invalid JSON input".to_owned(),
                        ));
                    }
                    if block.value["type"] == "text"
                        && block.value["text"].as_str().is_none_or(str::is_empty)
                    {
                        continue;
                    }
                    if block.value["type"] == "thinking"
                        && block.value["signature"].as_str().is_none_or(str::is_empty)
                    {
                        continue;
                    }
                    content.push(block.value);
                }
                let has_tool_use = content.iter().any(|block| block["type"] == "tool_use");
                if incomplete.is_none()
                    && stop_reason.as_deref() == Some("tool_use")
                    && !has_tool_use
                {
                    return Err(Failure::Retry(
                        "the model API finished with tool_use but sent no tool calls".to_owned(),
                    ));
                }
                let has_text = content.iter().any(|block| {
                    block["type"] == "text"
                        && block["text"]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                });
                if !has_tool_use && !has_text {
                    content.clear();
                } else {
                    while content.last().is_some_and(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    }) {
                        content.pop();
                    }
                }
                let items = if content.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({ "role": "assistant", "content": content })]
                };
                return Ok(Reply {
                    items,
                    usage: usage.finish()?,
                    seconds: started.elapsed().as_secs_f64(),
                    incomplete,
                });
            }
            Some("error") => {
                let kind = event["error"]["type"].as_str();
                return Err(
                    if kind.is_some_and(|kind| REJECTION_TYPES.contains(&kind)) {
                        Failure::Rejected(data)
                    } else if matches!(
                        kind,
                        Some("authentication_error" | "permission_error" | "not_found_error")
                    ) {
                        Failure::Fatal(format!("the model API reported {data}"))
                    } else {
                        Failure::Retry(format!("the model API reported {data}"))
                    },
                );
            }
            _ => {}
        }
        data.clear();
    }
    Err(Failure::Connection(
        "the stream ended before message_stop".to_owned(),
    ))
}

struct OpenRouterToolCall {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

fn openrouter_stream_error(data: &str, event: &Value) -> Failure {
    let error = &event["error"];
    let code_u64 = error["code"].as_u64();
    let code_str = error["code"].as_str();
    let kind = error["type"].as_str();
    if code_u64 == Some(402) || code_str == Some("402") {
        usage_limit(data, &[event])
    } else if matches!(code_u64, Some(400 | 413 | 422))
        || matches!(code_str, Some("400" | "413" | "422"))
        || kind.is_some_and(|kind| REJECTION_TYPES.contains(&kind))
        || code_str.is_some_and(|code| REJECTION_TYPES.contains(&code))
    {
        Failure::Rejected(data.to_owned())
    } else if matches!(code_u64, Some(401 | 403 | 404))
        || matches!(code_str, Some("401" | "403" | "404"))
        || matches!(
            kind,
            Some("authentication_error" | "permission_error" | "not_found_error")
        )
    {
        Failure::Fatal(format!("the model API reported {data}"))
    } else {
        Failure::Retry(format!("the model API reported {data}"))
    }
}

fn openrouter_merge_reasoning_details(accumulated: &mut Vec<Value>, incoming: &[Value]) {
    for detail in incoming {
        let Some(fields) = detail.as_object() else {
            accumulated.push(detail.clone());
            continue;
        };
        let detail_type = fields.get("type").and_then(Value::as_str);
        if !matches!(detail_type, Some("reasoning.text" | "reasoning.summary")) {
            accumulated.push(detail.clone());
            continue;
        }
        let detail_index = fields.get("index").and_then(Value::as_u64);
        let detail_id = fields.get("id").and_then(Value::as_str);
        let id_matches =
            |existing: &Value| match (existing.get("id").and_then(Value::as_str), detail_id) {
                (Some(left), Some(right)) => left == right,
                _ => true,
            };
        let target = if let Some(index) = detail_index {
            accumulated.iter_mut().rev().find(|existing| {
                existing.get("index").and_then(Value::as_u64) == Some(index)
                    && existing.get("type").and_then(Value::as_str) == detail_type
                    && id_matches(existing)
            })
        } else {
            accumulated.last_mut().filter(|existing| {
                existing.get("type").and_then(Value::as_str) == detail_type && id_matches(existing)
            })
        };
        if let Some(existing) = target {
            for (key, value) in fields {
                if matches!(key.as_str(), "text" | "summary" | "signature") {
                    if let Some(delta) = value.as_str() {
                        append_string_field(existing, key, delta);
                    }
                } else if !value.is_null()
                    && let Some(object) = existing.as_object_mut()
                    && object.get(key).is_none_or(Value::is_null)
                {
                    object.insert(key.clone(), value.clone());
                }
            }
        } else {
            accumulated.push(detail.clone());
        }
    }
}

fn openrouter_usage(usage: &Value) -> Result<Usage, Failure> {
    let read = |value: &Value| {
        value
            .as_u64()
            .ok_or_else(|| Failure::Fatal(format!("the reply carried the usage {usage}")))
    };
    let cached_input_tokens = match &usage["prompt_tokens_details"]["cached_tokens"] {
        Value::Null => 0,
        value => read(value)?,
    };
    let usage = Usage {
        input_tokens: read(&usage["prompt_tokens"])?,
        cached_input_tokens,
        output_tokens: read(&usage["completion_tokens"])?,
    };
    if usage.cached_input_tokens > usage.input_tokens {
        return Err(Failure::Fatal(format!(
            "the reply counted {} cached of {} input tokens",
            usage.cached_input_tokens, usage.input_tokens
        )));
    }
    Ok(usage)
}

#[derive(Default)]
struct OpenRouterStream {
    content: String,
    reasoning: String,
    reasoning_content: String,
    reasoning_details: Vec<Value>,
    tool_calls: BTreeMap<usize, OpenRouterToolCall>,
    finish_reason: Option<String>,
    raw_usage: Option<Value>,
    saw_done: bool,
}

impl OpenRouterStream {
    fn push_event(&mut self, data: &str, event: Value) -> Result<(), Failure> {
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return Err(openrouter_stream_error(data, &event));
        }
        if event.get("usage").is_some_and(Value::is_object) {
            self.raw_usage = Some(event["usage"].clone());
        }
        if let Some(choice) = event["choices"]
            .as_array()
            .and_then(|choices| choices.first())
        {
            if let Some(reason) = choice["finish_reason"].as_str()
                && !reason.is_empty()
            {
                self.finish_reason = Some(reason.to_owned());
            }
            if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
                if let Some(text) = delta.get("content").and_then(Value::as_str) {
                    self.content.push_str(text);
                }
                if let Some(text) = delta.get("reasoning").and_then(Value::as_str) {
                    self.reasoning.push_str(text);
                }
                if let Some(text) = delta.get("reasoning_content").and_then(Value::as_str) {
                    self.reasoning_content.push_str(text);
                }
                if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                    openrouter_merge_reasoning_details(&mut self.reasoning_details, details);
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let Some(index) =
                            call["index"].as_u64().and_then(|n| usize::try_from(n).ok())
                        else {
                            return Err(Failure::Retry(
                                "a tool_calls delta carried no valid index".to_owned(),
                            ));
                        };
                        let entry =
                            self.tool_calls
                                .entry(index)
                                .or_insert_with(|| OpenRouterToolCall {
                                    id: String::new(),
                                    kind: "function".to_owned(),
                                    name: String::new(),
                                    arguments: String::new(),
                                });
                        if entry.id.is_empty()
                            && let Some(id) = call["id"].as_str()
                            && !id.is_empty()
                        {
                            entry.id = id.to_owned();
                        }
                        if let Some(kind) = call["type"].as_str()
                            && !kind.is_empty()
                        {
                            entry.kind = kind.to_owned();
                        }
                        if let Some(name) = call["function"]["name"].as_str() {
                            entry.name.push_str(name);
                        }
                        if let Some(arguments) = call["function"]["arguments"].as_str() {
                            entry.arguments.push_str(arguments);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn push_data(&mut self, data: &str) -> Result<bool, Failure> {
        if data.trim() == "[DONE]" {
            self.saw_done = true;
            return Ok(true);
        }
        let event: Value = serde_json::from_str(data)
            .map_err(|error| Failure::Retry(format!("a stream event was not JSON: {error}")))?;
        self.push_event(data, event)?;
        Ok(false)
    }
}

fn openrouter_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::Retry(format!("the reply was not JSON: {error}")))?;
    if parsed.get("error").is_some_and(|error| !error.is_null()) {
        return Err(openrouter_stream_error(body, &parsed));
    }
    let usage = openrouter_usage(&parsed["usage"])?;
    let choice = parsed["choices"]
        .as_array()
        .and_then(|choices| choices.first())
        .ok_or_else(|| Failure::Retry("the reply carried no choices".to_owned()))?;
    let incomplete = match choice["finish_reason"].as_str() {
        Some(reason @ ("length" | "content_filter")) => Some(json!({ "reason": reason })),
        _ => None,
    };
    let items = if let Some(object) = choice["message"].as_object() {
        let mut assistant = Value::Object(object.clone());
        if assistant.get("role").and_then(Value::as_str).is_none() {
            assistant["role"] = Value::String("assistant".to_owned());
        }
        let has_calls =
            !tool_calls(Provider::OpenRouter, std::slice::from_ref(&assistant)).is_empty();
        let has_text = !reply_text(Provider::OpenRouter, std::slice::from_ref(&assistant))
            .trim()
            .is_empty();
        if has_calls || has_text {
            vec![assistant]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    Ok(Reply {
        items,
        usage,
        seconds: started.elapsed().as_secs_f64(),
        incomplete,
    })
}

fn call_openrouter(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: &Target<'_>,
) -> Result<Reply, Failure> {
    let url = request_url(target, request.api_base, "/chat/completions");
    let started = Instant::now();
    let mut http_request = build_post(http, &url, request.timeout)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if let Target::Direct { token } = target {
        http_request = http_request.header("Authorization", format!("Bearer {token}"));
    }
    let response = http_request
        .send(openrouter_request_body(request).to_string())
        .map_err(|error| transport_failure(&format!("the request to {url} failed"), error))?;
    let status = response.status().as_u16();
    if status != 200 {
        let proxy_kind = proxy_error_kind(target, &response);
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure(&format!("status {status}, body unread"), error))?;
        if let Some(failure) = proxy_error_failure(proxy_kind.as_deref(), status, &body) {
            return Err(failure);
        }
        return Err(if status == 402 {
            let answer = serde_json::from_str(&body).unwrap_or(Value::Null);
            usage_limit(&body, &[&answer])
        } else if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::Retry(format!("status {status}: {body}"))
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    if is_json_non_sse(&response) {
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| transport_failure("the reply body broke", error))?;
        return openrouter_json_reply(&body, started);
    }
    let mut state = OpenRouterStream::default();
    let mut data = String::new();
    for line in BufReader::new(response.into_body().into_reader()).lines() {
        let line = line.map_err(|error| transport_failure("the stream broke", error.into()))?;
        if line.starts_with(':') {
            continue;
        }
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
        let done = state.push_data(&data)?;
        data.clear();
        if done {
            break;
        }
    }
    if !state.saw_done && !data.is_empty() {
        if data.trim() == "[DONE]" {
            state.saw_done = true;
        } else if let Ok(event) = serde_json::from_str::<Value>(&data) {
            state.push_event(&data, event)?;
        }
    }
    if !state.saw_done {
        return Err(Failure::Connection(
            "the stream ended before [DONE]".to_owned(),
        ));
    }
    if state.finish_reason.as_deref() == Some("error") {
        return Err(Failure::Retry(
            "the model API finished with error".to_owned(),
        ));
    }
    let Some(reason) = state.finish_reason.as_deref() else {
        return Err(Failure::Connection(
            "the stream ended before finish_reason".to_owned(),
        ));
    };
    let incomplete = match reason {
        "length" | "content_filter" => Some(json!({ "reason": reason })),
        _ => None,
    };
    let Some(raw_usage) = state.raw_usage else {
        return Err(Failure::Fatal(
            "the reply carried no usage counts".to_owned(),
        ));
    };
    let usage = openrouter_usage(&raw_usage)?;
    let mut kept_calls = Vec::with_capacity(state.tool_calls.len());
    for (_, call) in state.tool_calls {
        if incomplete.is_some() {
            let valid = !call.id.is_empty()
                && !call.name.is_empty()
                && serde_json::from_str::<Value>(&call.arguments)
                    .is_ok_and(|parsed| parsed.is_object());
            if !valid {
                continue;
            }
        } else if call.id.is_empty() || call.name.is_empty() {
            return Err(Failure::Retry(
                "a tool call was missing id or name".to_owned(),
            ));
        }
        kept_calls.push(json!({
            "id": call.id,
            "type": call.kind,
            "function": {
                "name": call.name,
                "arguments": call.arguments,
            },
        }));
    }
    if incomplete.is_none()
        && matches!(reason, "tool_calls" | "function_call")
        && kept_calls.is_empty()
    {
        return Err(Failure::Retry(
            "the model API finished with tool_calls but sent no tool calls".to_owned(),
        ));
    }
    let items = if state.content.trim().is_empty() && kept_calls.is_empty() {
        Vec::new()
    } else {
        let content_value = if state.content.is_empty() && !kept_calls.is_empty() {
            Value::Null
        } else {
            Value::String(state.content)
        };
        let mut assistant = json!({
            "role": "assistant",
            "content": content_value,
        });
        if !state.reasoning.is_empty() {
            assistant["reasoning"] = Value::String(state.reasoning);
        }
        if !state.reasoning_content.is_empty() {
            assistant["reasoning_content"] = Value::String(state.reasoning_content);
        }
        if !state.reasoning_details.is_empty() {
            assistant["reasoning_details"] = Value::Array(state.reasoning_details);
        }
        if !kept_calls.is_empty() {
            assistant["tool_calls"] = Value::Array(kept_calls);
        }
        vec![assistant]
    };
    Ok(Reply {
        items,
        usage,
        seconds: started.elapsed().as_secs_f64(),
        incomplete,
    })
}

fn openai_usage(usage: &Value) -> Result<Usage, Failure> {
    let read = |value: &Value| {
        value
            .as_u64()
            .ok_or_else(|| Failure::Fatal(format!("the reply carried the usage {usage}")))
    };
    let cached_input_tokens = match &usage["input_tokens_details"]["cached_tokens"] {
        Value::Null => 0,
        value => read(value)?,
    };
    let usage = Usage {
        input_tokens: read(&usage["input_tokens"])?,
        cached_input_tokens,
        output_tokens: read(&usage["output_tokens"])?,
    };
    if usage.cached_input_tokens > usage.input_tokens {
        return Err(Failure::Fatal(format!(
            "the reply counted {} cached of {} input tokens",
            usage.cached_input_tokens, usage.input_tokens
        )));
    }
    Ok(usage)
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
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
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
