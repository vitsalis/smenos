use super::{
    Failure, ModelResponse, Reply, Request, Target, Usage, classify_api_error,
    is_valid_json_object_str, parse_sse_json, read_sse_events, reply_text, send_model_request,
    tool_calls,
};
use crate::session::Provider;
use serde_json::{Value, json};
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

fn push_stripped_item(items: &mut Vec<Value>, raw: &Value) {
    let mut item = raw.clone();
    if let Some(fields) = item.as_object_mut() {
        fields.remove("id");
    }
    items.push(item);
}

fn extend_stripped_items(items: &mut Vec<Value>, raw_items: &Value) {
    if let Some(output) = raw_items.as_array() {
        for raw in output {
            push_stripped_item(items, raw);
        }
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

fn openai_finish_reply(
    mut items: Vec<Value>,
    usage_raw: &Value,
    incomplete: Option<Value>,
    started: Instant,
) -> Result<Reply, Failure> {
    let elapsed = started.elapsed().as_secs_f64();
    let parsed_usage = openai_usage(usage_raw);
    let billed_usage = parsed_usage.as_ref().ok().copied();
    if incomplete.is_some() {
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
            elapsed,
        ));
    }
    let has_calls = !tool_calls(Provider::OpenAiResponses, &items).is_empty();
    let has_text = !reply_text(Provider::OpenAiResponses, &items)
        .trim()
        .is_empty();
    if !has_calls && !has_text {
        items.clear();
    } else {
        while items.last().is_some_and(|item| item["type"] == "reasoning") {
            items.pop();
        }
    }
    Ok(Reply {
        items,
        usage: parsed_usage?,
        seconds: elapsed,
        incomplete,
    })
}

fn openai_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::retry(format!("the reply was not JSON: {error}")))?;
    if parsed["status"] == "failed"
        || parsed["type"] == "error"
        || parsed.get("error").is_some_and(|error| !error.is_null())
    {
        return Err(classify_api_error(
            Provider::OpenAiResponses,
            body,
            &[&parsed, &parsed["response"]],
        ));
    }
    let mut items = Vec::new();
    extend_stripped_items(&mut items, &parsed["output"]);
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
    openai_finish_reply(items, &parsed["usage"], incomplete, started)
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
                push_stripped_item(&mut self.items, &event["item"]);
            }
            Some("response.completed") => {
                let mut items = std::mem::take(&mut self.items);
                if items.is_empty() {
                    extend_stripped_items(&mut items, &event["response"]["output"]);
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
                return openai_finish_reply(items, &event["response"]["usage"], None, started)
                    .map(Some);
            }
            Some("response.incomplete") => {
                let mut items = std::mem::take(&mut self.items);
                if items.is_empty() {
                    extend_stripped_items(&mut items, &event["response"]["output"]);
                }
                return openai_finish_reply(
                    items,
                    &event["response"]["usage"],
                    Some(event["response"]["incomplete_details"].clone()),
                    started,
                )
                .map(Some);
            }
            Some("response.failed" | "error") => {
                return Err(classify_api_error(
                    Provider::OpenAiResponses,
                    data,
                    &[&event, &event["response"]],
                ));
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
    let (response, started) =
        send_model_request(http, request, target, openai_request_body(request))?;
    match response {
        ModelResponse::Json(body) => openai_json_reply(&body, started),
        ModelResponse::Sse(body) => {
            let mut state = OpenAiStream::default();
            if let Some(reply) = read_sse_events(body, started, request.timeout, |data, at_eof| {
                let Some(event) = parse_sse_json(data, at_eof)? else {
                    return Ok(None);
                };
                state.push_event(data, event, started)
            })? {
                return Ok(reply);
            }
            Err(Failure::Connection(
                "the stream ended before response.completed".to_owned(),
            ))
        }
    }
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
