use super::{
    Failure, REJECTION_CODES, REJECTION_TYPES, Reply, ReplyEncoding, Request, Target, Usage,
    append_string_field, build_post, is_valid_json_object_str, parse_retry_after_seconds,
    proxy_error_failure, proxy_error_kind, reply_encoding, reply_text, request_url, tool_calls,
    transport_failure, usage_limit,
};
use crate::session::Provider;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::time::Instant;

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
        || code_str.is_some_and(|code| REJECTION_CODES.contains(&code))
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
        Failure::retry(format!("the model API reported {data}"))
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
    let cache_write_input_tokens = match &usage["prompt_tokens_details"]["cache_write_tokens"] {
        Value::Null => 0,
        value => read(value)?,
    };
    let usage = Usage {
        input_tokens: read(&usage["prompt_tokens"])?,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens: read(&usage["completion_tokens"])?,
    };
    if usage
        .cached_input_tokens
        .checked_add(usage.cache_write_input_tokens)
        .is_none_or(|sum| sum > usage.input_tokens)
    {
        return Err(Failure::Fatal(format!(
            "the reply counted {} cached and {} cache_write of {} input tokens",
            usage.cached_input_tokens, usage.cache_write_input_tokens, usage.input_tokens
        )));
    }
    Ok(usage)
}

fn validate_openrouter_tool_call(
    id: &str,
    name: &str,
    arguments: &str,
    is_incomplete: bool,
    billed_usage: Option<Usage>,
    seconds: f64,
) -> Result<bool, Failure> {
    let valid_id = !id.is_empty();
    let valid_name = !name.is_empty();
    if is_incomplete {
        return Ok(valid_id && valid_name && is_valid_json_object_str(arguments));
    }
    if !valid_id || !valid_name {
        return Err(Failure::retry_billed(
            "a tool call was missing id or name",
            billed_usage,
            seconds,
        ));
    }
    Ok(true)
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
                            return Err(Failure::retry(
                                "a tool_calls delta carried no valid index",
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
            .map_err(|error| Failure::retry(format!("a stream event was not JSON: {error}")))?;
        self.push_event(data, event)?;
        Ok(false)
    }
}

fn openrouter_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::retry(format!("the reply was not JSON: {error}")))?;
    if parsed.get("error").is_some_and(|error| !error.is_null()) {
        return Err(openrouter_stream_error(body, &parsed));
    }
    let elapsed = started.elapsed().as_secs_f64();
    let parsed_usage = openrouter_usage(&parsed["usage"]);
    let billed_usage = parsed_usage.as_ref().ok().copied();
    let choice = parsed["choices"]
        .as_array()
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            Failure::retry_billed("the reply carried no choices", billed_usage, elapsed)
        })?;
    let finish_reason = choice["finish_reason"].as_str();
    if finish_reason == Some("error") {
        return Err(Failure::retry_billed(
            "the model API finished with error",
            billed_usage,
            elapsed,
        ));
    }
    let usage = parsed_usage?;
    let incomplete = match finish_reason {
        Some(reason @ ("length" | "content_filter")) => Some(json!({ "reason": reason })),
        _ => None,
    };
    let is_incomplete = incomplete.is_some();
    let items = if let Some(object) = choice["message"].as_object() {
        let mut assistant_map = object.clone();
        if !assistant_map
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| !role.is_empty())
        {
            assistant_map.insert("role".to_owned(), Value::String("assistant".to_owned()));
        }
        let mut kept_calls = Vec::new();
        match assistant_map.get("tool_calls") {
            None | Some(Value::Null) => {}
            Some(Value::Array(raw_calls)) => {
                for call in raw_calls {
                    let id = call["id"].as_str().unwrap_or_default();
                    let name = call["function"]["name"].as_str().unwrap_or_default();
                    let normalized_args = match &call["function"]["arguments"] {
                        Value::String(raw) => raw.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    if validate_openrouter_tool_call(
                        id,
                        name,
                        &normalized_args,
                        is_incomplete,
                        Some(usage),
                        elapsed,
                    )? {
                        let mut normalized = call.clone();
                        if !normalized["function"]["arguments"].is_string() {
                            normalized["function"]["arguments"] = Value::String(normalized_args);
                        }
                        kept_calls.push(normalized);
                    }
                }
            }
            Some(_) => {
                return Err(Failure::retry_billed(
                    "message.tool_calls was not an array",
                    Some(usage),
                    elapsed,
                ));
            }
        }
        if !is_incomplete
            && matches!(finish_reason, Some("tool_calls" | "function_call"))
            && kept_calls.is_empty()
        {
            return Err(Failure::retry_billed(
                "the model API finished with tool_calls but sent no tool calls",
                Some(usage),
                elapsed,
            ));
        }
        if kept_calls.is_empty() {
            assistant_map.remove("tool_calls");
        } else {
            assistant_map.insert("tool_calls".to_owned(), Value::Array(kept_calls));
        }
        let assistant = Value::Object(assistant_map);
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
    } else if !is_incomplete && matches!(finish_reason, Some("tool_calls" | "function_call")) {
        return Err(Failure::retry_billed(
            "the model API finished with tool_calls but sent no tool calls",
            Some(usage),
            elapsed,
        ));
    } else {
        Vec::new()
    };
    Ok(Reply {
        items,
        usage,
        seconds: elapsed,
        incomplete,
    })
}

pub(super) fn call_openrouter(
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
        let retry_after = parse_retry_after_seconds(&response);
        let body = response
            .into_body()
            .with_config()
            .limit(10 * 1024 * 1024)
            .read_to_string()
            .map_err(|error| transport_failure(&format!("status {status}, body unread"), error))?;
        if let Some(failure) =
            proxy_error_failure(proxy_kind.as_deref(), status, &body, retry_after)
        {
            return Err(failure);
        }
        return Err(if status == 402 {
            let answer = serde_json::from_str(&body).unwrap_or(Value::Null);
            usage_limit(&body, &[&answer])
        } else if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::retry_after(format!("status {status}: {body}"), retry_after)
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    if matches!(reply_encoding(&response)?, ReplyEncoding::Json) {
        let body = response
            .into_body()
            .with_config()
            .limit(10 * 1024 * 1024)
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
    let elapsed = started.elapsed().as_secs_f64();
    let billed_usage = state
        .raw_usage
        .as_ref()
        .and_then(|raw| openrouter_usage(raw).ok());
    if state.finish_reason.as_deref() == Some("error") {
        return Err(Failure::retry_billed(
            "the model API finished with error",
            billed_usage,
            elapsed,
        ));
    }
    let Some(reason) = state.finish_reason.as_deref() else {
        return Err(Failure::retry_billed(
            "the model API sent [DONE] without finish_reason",
            billed_usage,
            elapsed,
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
    let is_incomplete = incomplete.is_some();
    let mut kept_calls = Vec::with_capacity(state.tool_calls.len());
    for (_, call) in state.tool_calls {
        if !validate_openrouter_tool_call(
            &call.id,
            &call.name,
            &call.arguments,
            is_incomplete,
            Some(usage),
            elapsed,
        )? {
            continue;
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
    if !is_incomplete && matches!(reason, "tool_calls" | "function_call") && kept_calls.is_empty() {
        return Err(Failure::retry_billed(
            "the model API finished with tool_calls but sent no tool calls",
            Some(usage),
            elapsed,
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
        seconds: elapsed,
        incomplete,
    })
}
