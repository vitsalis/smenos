use super::{
    Failure, REJECTION_CODES, REJECTION_TYPES, Reply, ReplyEncoding, Request, Target,
    USAGE_LIMIT_CODE, Usage, build_post, is_valid_json_object_str, parse_retry_after_seconds,
    proxy_error_failure, proxy_error_kind, read_body_lossy, read_body_utf8, reply_encoding,
    reply_text, request_url, tool_calls, transport_failure, usage_limit,
};
use crate::session::Provider;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::time::Instant;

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

fn openai_error_failure(raw: &str, holders: &[&Value]) -> Failure {
    if holders.iter().copied().any(holder_has_usage_limit) {
        usage_limit(raw, holders)
    } else if holders.iter().copied().any(holder_is_rejected) {
        Failure::Rejected(raw.to_owned())
    } else if holders.iter().copied().any(holder_is_fatal) {
        Failure::Fatal(format!("the model API reported {raw}"))
    } else {
        Failure::retry(format!("the model API reported {raw}"))
    }
}

fn has_openai_call_identity(item: &Value) -> bool {
    item["call_id"]
        .as_str()
        .is_some_and(|call_id| !call_id.is_empty())
        && item["name"].as_str().is_some_and(|name| !name.is_empty())
}

fn is_complete_openai_function_call(item: &Value) -> bool {
    has_openai_call_identity(item)
        && item["arguments"]
            .as_str()
            .is_some_and(is_valid_json_object_str)
}

fn openai_finish_items(
    items: &mut Vec<Value>,
    is_incomplete: bool,
    billed_usage: Option<Usage>,
    seconds: f64,
) -> Result<(), Failure> {
    if is_incomplete {
        items.retain(|item| {
            item["status"] != "incomplete"
                && (item["type"] != "function_call" || is_complete_openai_function_call(item))
        });
    } else if items
        .iter()
        .any(|item| item["type"] == "function_call" && !has_openai_call_identity(item))
    {
        return Err(Failure::retry_billed(
            "a function_call item was missing call_id or name",
            billed_usage,
            seconds,
        ));
    }
    let has_calls = !tool_calls(Provider::OpenAiResponses, items).is_empty();
    let has_text = !reply_text(Provider::OpenAiResponses, items)
        .trim()
        .is_empty();
    if !has_calls && !has_text {
        items.clear();
        return Ok(());
    }
    while items.last().is_some_and(|item| item["type"] == "reasoning") {
        items.pop();
    }
    Ok(())
}

fn openai_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::retry(format!("the reply was not JSON: {error}")))?;
    if parsed["status"] == "failed"
        || parsed["type"] == "error"
        || parsed.get("error").is_some_and(|error| !error.is_null())
    {
        return Err(openai_error_failure(body, &[&parsed, &parsed["response"]]));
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
    let elapsed = started.elapsed().as_secs_f64();
    let parsed_usage = openai_usage(&parsed["usage"]);
    openai_finish_items(
        &mut items,
        incomplete.is_some(),
        parsed_usage.as_ref().ok().copied(),
        elapsed,
    )?;
    Ok(Reply {
        items,
        usage: parsed_usage?,
        seconds: elapsed,
        incomplete,
    })
}

#[derive(Default)]
struct OpenAiStream {
    items: Vec<Value>,
    delta_text: String,
    delta_refusal: String,
}

impl OpenAiStream {
    fn push_event(
        &mut self,
        data: &str,
        event: Value,
        started: Instant,
    ) -> Result<Option<Reply>, Failure> {
        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                if let Some(delta) = event["delta"].as_str() {
                    self.delta_text.push_str(delta);
                }
            }
            Some("response.refusal.delta") => {
                if let Some(delta) = event["delta"].as_str() {
                    self.delta_refusal.push_str(delta);
                }
            }
            Some("response.output_item.done") => {
                let mut item = event["item"].clone();
                if let Some(fields) = item.as_object_mut() {
                    fields.remove("id");
                }
                self.items.push(item);
            }
            Some("response.completed") => {
                let mut items = std::mem::take(&mut self.items);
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
                if items.is_empty()
                    && (!self.delta_text.is_empty() || !self.delta_refusal.is_empty())
                {
                    let mut parts = Vec::new();
                    if !self.delta_text.is_empty() {
                        parts.push(json!({ "type": "output_text", "text": self.delta_text }));
                    }
                    if !self.delta_refusal.is_empty() {
                        parts.push(json!({ "type": "refusal", "refusal": self.delta_refusal }));
                    }
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": parts,
                    }));
                }
                let elapsed = started.elapsed().as_secs_f64();
                let parsed_usage = openai_usage(&event["response"]["usage"]);
                openai_finish_items(
                    &mut items,
                    false,
                    parsed_usage.as_ref().ok().copied(),
                    elapsed,
                )?;
                return Ok(Some(Reply {
                    items,
                    usage: parsed_usage?,
                    seconds: elapsed,
                    incomplete: None,
                }));
            }
            Some("response.incomplete") => {
                let mut items = std::mem::take(&mut self.items);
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
                let elapsed = started.elapsed().as_secs_f64();
                let parsed_usage = openai_usage(&event["response"]["usage"]);
                openai_finish_items(
                    &mut items,
                    true,
                    parsed_usage.as_ref().ok().copied(),
                    elapsed,
                )?;
                return Ok(Some(Reply {
                    items,
                    usage: parsed_usage?,
                    seconds: elapsed,
                    incomplete: Some(event["response"]["incomplete_details"].clone()),
                }));
            }
            Some("response.failed" | "error") => {
                return Err(openai_error_failure(data, &[&event, &event["response"]]));
            }
            _ => {}
        }
        Ok(None)
    }
}

pub(super) fn call_openai(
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
        let is_usage_limit = status == 402
            || (parsed.is_object()
                && (holder_has_usage_limit(&parsed)
                    || holder_has_usage_limit(&parsed["response"])))
            || body.contains(USAGE_LIMIT_CODE);
        return Err(if is_usage_limit {
            usage_limit(&body, &[&parsed, &parsed["response"]])
        } else if status == 400 || status == 413 || status == 422 {
            Failure::Rejected(format!("status {status}: {body}"))
        } else if status == 408 || status == 429 || status >= 500 {
            Failure::retry_after(format!("status {status}: {body}"), retry_after)
        } else {
            Failure::Fatal(format!("the model API answered {status}: {body}"))
        });
    }
    if matches!(reply_encoding(&response)?, ReplyEncoding::Json) {
        let body = read_body_utf8(response.into_body(), "the reply body broke")?;
        return openai_json_reply(&body, started);
    }
    let mut state = OpenAiStream::default();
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
            .map_err(|error| Failure::retry(format!("a stream event was not JSON: {error}")))?;
        if let Some(reply) = state.push_event(&data, event, started)? {
            return Ok(reply);
        }
        data.clear();
    }
    if !data.is_empty()
        && let Ok(event) = serde_json::from_str::<Value>(&data)
        && let Some(reply) = state.push_event(&data, event, started)?
    {
        return Ok(reply);
    }
    Err(Failure::Connection(
        "the stream ended before response.completed".to_owned(),
    ))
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
        cache_write_input_tokens: 0,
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
