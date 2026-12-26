use super::{
    Failure, ModelResponse, Reply, Request, Target, Usage, append_string_field, classify_api_error,
    parse_sse_json, read_sse_events, send_model_request,
};
use crate::session::Provider;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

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

struct AnthropicBlock {
    value: Value,
    partial_json: String,
    stopped: bool,
}

#[derive(Default)]
pub struct AnthropicUsage {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation_overflowed: bool,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl AnthropicUsage {
    pub fn update(&mut self, raw: &Value) {
        if let Some(value) = raw["input_tokens"].as_u64() {
            self.input_tokens = Some(value);
        }
        if let Some(value) = raw["cache_creation_input_tokens"].as_u64() {
            self.cache_creation_input_tokens = Some(value);
            self.cache_creation_overflowed = false;
        } else if let Some(cc) = raw.get("cache_creation").and_then(Value::as_object) {
            let mut sum: u64 = 0;
            let mut any = false;
            let mut overflowed = false;
            for val in cc.values() {
                if let Some(tokens) = val.as_u64() {
                    any = true;
                    match sum.checked_add(tokens) {
                        Some(next) => sum = next,
                        None => {
                            sum = u64::MAX;
                            overflowed = true;
                        }
                    }
                }
            }
            if any {
                self.cache_creation_input_tokens = Some(sum);
                self.cache_creation_overflowed = overflowed;
            }
        }
        if let Some(value) = raw["cache_read_input_tokens"].as_u64() {
            self.cache_read_input_tokens = Some(value);
        }
        if let Some(value) = raw["output_tokens"].as_u64() {
            self.output_tokens = Some(value);
        }
    }

    pub fn current_usage(&self) -> Option<Usage> {
        if self.input_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
            && self.output_tokens.is_none()
        {
            return None;
        }
        let uncached = self.input_tokens.unwrap_or(0);
        let cache_creation = self.cache_creation_input_tokens.unwrap_or(0);
        let cache_read = self.cache_read_input_tokens.unwrap_or(0);
        let total_input = uncached
            .saturating_add(cache_creation)
            .saturating_add(cache_read);
        let cached = cache_read.min(total_input);
        let cache_write = cache_creation.min(total_input - cached);
        Some(Usage {
            input_tokens: total_input,
            cached_input_tokens: cached,
            cache_write_input_tokens: cache_write,
            output_tokens: self.output_tokens.unwrap_or(0),
        })
    }

    fn finish(self) -> Result<Usage, Failure> {
        if self.cache_creation_overflowed {
            return Err(Failure::Fatal(
                "the reply overflowed input token counts".to_owned(),
            ));
        }
        let (Some(uncached), Some(output_tokens)) = (self.input_tokens, self.output_tokens) else {
            return Err(Failure::Fatal(
                "the reply carried incomplete usage counts".to_owned(),
            ));
        };
        let cache_creation = self.cache_creation_input_tokens.unwrap_or(0);
        let cache_read = self.cache_read_input_tokens.unwrap_or(0);
        let Some(input_tokens) = uncached
            .checked_add(cache_creation)
            .and_then(|sum| sum.checked_add(cache_read))
        else {
            return Err(Failure::Fatal(
                "the reply overflowed input token counts".to_owned(),
            ));
        };
        Ok(Usage {
            input_tokens,
            cached_input_tokens: cache_read,
            cache_write_input_tokens: cache_creation,
            output_tokens,
        })
    }
}

#[derive(Default)]
struct AnthropicStream {
    blocks: BTreeMap<u64, AnthropicBlock>,
    usage: AnthropicUsage,
    stop_reason: Option<String>,
    saw_message_delta: bool,
}

impl AnthropicStream {
    fn push_event(
        &mut self,
        data: &str,
        event: Value,
        started: Instant,
    ) -> Result<Option<Reply>, Failure> {
        match event["type"].as_str() {
            Some("message_start") => {
                self.usage.update(&event["message"]["usage"]);
            }
            Some("content_block_start") => {
                if let Some(index) = event["index"].as_u64() {
                    self.blocks.insert(
                        index,
                        AnthropicBlock {
                            value: event["content_block"].clone(),
                            partial_json: String::new(),
                            stopped: false,
                        },
                    );
                }
            }
            Some("content_block_delta") => {
                if let Some(index) = event["index"].as_u64()
                    && let Some(block) = self.blocks.get_mut(&index)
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
                if let Some(index) = event["index"].as_u64()
                    && let Some(block) = self.blocks.get_mut(&index)
                {
                    block.stopped = true;
                    if block.value["type"] == "tool_use" && !block.partial_json.is_empty() {
                        block.value["input"] = serde_json::from_str::<Value>(&block.partial_json)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or(Value::Null);
                    }
                }
            }
            Some("message_delta") => {
                self.saw_message_delta = true;
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                self.usage.update(&event["usage"]);
            }
            Some("message_stop") => {
                let usage = std::mem::take(&mut self.usage);
                if !self.saw_message_delta {
                    return Err(Failure::retry_billed(
                        "the model API sent message_stop without message_delta",
                        usage.finish().ok(),
                        started.elapsed().as_secs_f64(),
                    ));
                }
                let ordered_blocks: Vec<AnthropicBlock> =
                    std::mem::take(&mut self.blocks).into_values().collect();
                return anthropic_finish_blocks(
                    ordered_blocks,
                    self.stop_reason.as_deref(),
                    usage,
                    started,
                )
                .map(Some);
            }
            Some("error") => {
                return Err(classify_api_error(Provider::Anthropic, data, &[&event]));
            }
            _ => {}
        }
        Ok(None)
    }
}

fn anthropic_finish_blocks(
    blocks: Vec<AnthropicBlock>,
    stop_reason: Option<&str>,
    usage: AnthropicUsage,
    started: Instant,
) -> Result<Reply, Failure> {
    let elapsed = started.elapsed().as_secs_f64();
    let finished_usage = usage.finish();
    let billed_usage = finished_usage.as_ref().ok().copied();
    if stop_reason == Some("refusal") {
        let detail: String = blocks
            .iter()
            .filter(|block| block.value["type"] == "text")
            .filter_map(|block| block.value["text"].as_str())
            .collect();
        let trimmed = detail.trim();
        let message = if trimmed.is_empty() {
            "the model API refused the request (stop_reason: refusal)".to_owned()
        } else {
            format!("the model API refused the request: {trimmed}")
        };
        return Err(Failure::refused(message, billed_usage, elapsed));
    }
    let incomplete = match stop_reason {
        Some(reason @ ("max_tokens" | "model_context_window_exceeded" | "pause_turn")) => {
            Some(json!({ "reason": reason }))
        }
        _ => None,
    };
    let mut content = Vec::with_capacity(blocks.len());
    for block in blocks {
        if !block.stopped {
            if incomplete.is_some() {
                continue;
            }
            return Err(Failure::retry_billed(
                "a content block ended before content_block_stop",
                billed_usage,
                elapsed,
            ));
        }
        if block.value["type"] == "tool_use" {
            let valid_input = block.value["input"].is_object();
            let valid_id = block.value["id"].as_str().is_some_and(|id| !id.is_empty());
            let valid_name = block.value["name"]
                .as_str()
                .is_some_and(|name| !name.is_empty());
            if !valid_input || !valid_id || !valid_name {
                if incomplete.is_some() {
                    continue;
                }
                if !valid_input {
                    return Err(Failure::retry_billed(
                        "a tool_use block carried invalid JSON input",
                        billed_usage,
                        elapsed,
                    ));
                }
                return Err(Failure::retry_billed(
                    "a tool_use block was missing id or name",
                    billed_usage,
                    elapsed,
                ));
            }
        }
        if block.value["type"] == "text"
            && block.value["text"]
                .as_str()
                .is_none_or(|text| text.trim().is_empty())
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
    if incomplete.is_none() && stop_reason == Some("tool_use") && !has_tool_use {
        return Err(Failure::retry_billed(
            "the model API finished with tool_use but sent no tool calls",
            billed_usage,
            elapsed,
        ));
    }
    let has_text = content.iter().any(|block| block["type"] == "text");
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
    Ok(Reply {
        items,
        usage: finished_usage?,
        seconds: elapsed,
        incomplete,
    })
}

fn anthropic_json_reply(body: &str, started: Instant) -> Result<Reply, Failure> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|error| Failure::retry(format!("the reply was not JSON: {error}")))?;
    if parsed["type"] == "error" || parsed.get("error").is_some_and(|error| !error.is_null()) {
        return Err(classify_api_error(Provider::Anthropic, body, &[&parsed]));
    }
    let raw_blocks = parsed["content"]
        .as_array()
        .ok_or_else(|| Failure::retry("the reply carried no content array"))?;
    let blocks: Vec<AnthropicBlock> = raw_blocks
        .iter()
        .map(|block| AnthropicBlock {
            value: block.clone(),
            partial_json: String::new(),
            stopped: true,
        })
        .collect();
    let mut usage = AnthropicUsage::default();
    usage.update(&parsed["usage"]);
    anthropic_finish_blocks(blocks, parsed["stop_reason"].as_str(), usage, started)
}

pub(super) fn call_anthropic(
    http: &ureq::Agent,
    request: &Request<'_>,
    target: &Target<'_>,
) -> Result<Reply, Failure> {
    let (response, started) =
        send_model_request(http, request, target, anthropic_request_body(request))?;
    match response {
        ModelResponse::Json(body) => anthropic_json_reply(&body, started),
        ModelResponse::Sse(body) => {
            let mut state = AnthropicStream::default();
            if let Some(reply) = read_sse_events(body, started, request.timeout, |data, at_eof| {
                let Some(event) = parse_sse_json(data, at_eof)? else {
                    return Ok(None);
                };
                state.push_event(data, event, started)
            })? {
                return Ok(reply);
            }
            Err(Failure::Connection(
                "the stream ended before message_stop".to_owned(),
            ))
        }
    }
}
