use crate::config::{Prices, Provider};
use crate::fs_safe::{ensure_dir_exists, file_write_atomic, remove_file_if_exists};
use crate::spend::{
    ProxyUsageSnapshot, TokenCounts, add_finite_dollars, read_proxy_usage_snapshot,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const OPENAI_USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

const MAX_JSON_METER_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FALLBACK_RAW_BYTES: usize = 1024 * 1024;
const OVERFLOW_SAMPLE_BYTES: usize = 64 * 1024;

struct LedgerState {
    generation: u64,
    snapshot: ProxyUsageSnapshot,
}

pub(super) struct SlotUsageLedger {
    usage_path: Option<PathBuf>,
    persist_on_reset: bool,
    authoritative_builtin: bool,
    state: Mutex<LedgerState>,
}

fn openai_holder_has_usage_limit(holder: &Value) -> bool {
    let error = &holder["error"];
    holder["code"].as_str() == Some(OPENAI_USAGE_LIMIT_CODE)
        || error["code"].as_str() == Some(OPENAI_USAGE_LIMIT_CODE)
        || error["type"].as_str() == Some(OPENAI_USAGE_LIMIT_CODE)
        || holder["message"]
            .as_str()
            .is_some_and(|msg| msg.contains(OPENAI_USAGE_LIMIT_CODE))
        || error["message"]
            .as_str()
            .is_some_and(|msg| msg.contains(OPENAI_USAGE_LIMIT_CODE))
}

pub(super) fn detect_non_2xx_usage_limit(
    provider: Provider,
    status_code: u16,
    body_bytes: &[u8],
) -> Option<String> {
    let body = String::from_utf8_lossy(body_bytes);
    let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
    let is_limit = match provider {
        Provider::OpenAiResponses => {
            status_code == 402
                || (parsed.is_object()
                    && (openai_holder_has_usage_limit(&parsed)
                        || openai_holder_has_usage_limit(&parsed["response"])))
                || body.contains(OPENAI_USAGE_LIMIT_CODE)
        }
        Provider::Anthropic => status_code == 402,
        Provider::OpenRouter => {
            status_code == 402
                || parsed["error"]["code"].as_u64() == Some(402)
                || parsed["error"]["code"].as_str() == Some("402")
        }
    };
    if !is_limit {
        return None;
    }
    let fallback = body.trim();
    let msg = parsed["error"]["message"]
        .as_str()
        .or_else(|| parsed["message"].as_str())
        .unwrap_or(if fallback.is_empty() {
            "upstream usage limit reached"
        } else {
            fallback
        });
    Some(msg.to_owned())
}

fn persist_snapshot(path: &Path, snapshot: &ProxyUsageSnapshot) -> Result<(), String> {
    let Ok(mut bytes) = serde_json::to_vec(snapshot) else {
        unreachable!("proxy usage snapshot serializes to JSON");
    };
    bytes.push(b'\n');
    file_write_atomic(path, &bytes)
}

pub(super) fn add_clamped_tokens(current: TokenCounts, delta: TokenCounts) -> TokenCounts {
    if let (Some(input), Some(cached), Some(cache_write), Some(output)) = (
        current.input_tokens.checked_add(delta.input_tokens),
        current
            .cached_input_tokens
            .checked_add(delta.cached_input_tokens),
        current
            .cache_write_input_tokens
            .checked_add(delta.cache_write_input_tokens),
        current.output_tokens.checked_add(delta.output_tokens),
    ) {
        return sanitize_counts(input, cached, cache_write, output);
    }
    let input = current.input_tokens.saturating_add(delta.input_tokens);
    let cached = current
        .cached_input_tokens
        .saturating_add(delta.cached_input_tokens);
    let cache_write = current
        .cache_write_input_tokens
        .saturating_add(delta.cache_write_input_tokens);
    let output = current.output_tokens.saturating_add(delta.output_tokens);
    sanitize_counts(input, cached, cache_write, output)
}

impl SlotUsageLedger {
    pub(super) fn load(
        usage_dir: Option<&Path>,
        slot_name: &str,
        persist_immediately: bool,
        authoritative_builtin: bool,
        seed_tokens: TokenCounts,
    ) -> Result<Self, String> {
        let usage_path = usage_dir.map(|dir| dir.join(format!("{slot_name}.json")));
        if persist_immediately && let Some(dir) = usage_dir {
            ensure_dir_exists(dir)?;
        }
        let existing = match usage_path.as_deref() {
            Some(path) => read_proxy_usage_snapshot(path)?,
            None => None,
        };
        let snapshot = match existing {
            Some(snapshot) => snapshot,
            None => {
                let seeded = ProxyUsageSnapshot {
                    tokens: seed_tokens,
                    peak_context_tokens: 0,
                    settled_dollars: 0.0,
                    priced_tokens: TokenCounts::default(),
                };
                if persist_immediately && let Some(path) = usage_path.as_deref() {
                    persist_snapshot(path, &seeded)?;
                }
                seeded
            }
        };
        Ok(Self {
            usage_path,
            persist_on_reset: persist_immediately,
            authoritative_builtin,
            state: Mutex::new(LedgerState {
                generation: 0,
                snapshot,
            }),
        })
    }

    pub(super) fn tokens(&self) -> TokenCounts {
        let guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.snapshot.tokens
    }

    pub(super) fn spent_dollars(&self, current_prices: &Prices) -> Result<f64, String> {
        let snapshot = {
            let guard = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.snapshot
        };
        snapshot.spent_dollars(current_prices)
    }

    pub(super) fn authoritative_builtin(&self) -> bool {
        self.authoritative_builtin
    }

    pub(super) fn current_generation(&self) -> u64 {
        let guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.generation
    }

    pub(super) fn record_with_peak(
        &self,
        generation: u64,
        delta_tokens: TokenCounts,
        call_peak_context: u64,
    ) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.generation != generation {
            return;
        }
        guard.snapshot.tokens = add_clamped_tokens(guard.snapshot.tokens, delta_tokens);
        guard.snapshot.peak_context_tokens =
            guard.snapshot.peak_context_tokens.max(call_peak_context);
        if let Some(path) = self.usage_path.as_deref() {
            if !self.persist_on_reset
                && let Some(parent) = path.parent()
            {
                let _ = ensure_dir_exists(parent);
            }
            let _ = persist_snapshot(path, &guard.snapshot);
        }
    }

    pub(super) fn record_priced_with_peak(
        &self,
        generation: u64,
        delta_tokens: TokenCounts,
        call_peak_context: u64,
        prices: &Prices,
    ) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.generation != generation {
            return;
        }
        let next_tokens = add_clamped_tokens(guard.snapshot.tokens, delta_tokens);
        let newly_priced = next_tokens.saturating_delta_from(guard.snapshot.priced_tokens);
        guard.snapshot.tokens = next_tokens;
        guard.snapshot.peak_context_tokens =
            guard.snapshot.peak_context_tokens.max(call_peak_context);
        if let Ok(added) = newly_priced.dollars(prices)
            && let Ok(total) =
                add_finite_dollars(guard.snapshot.settled_dollars, added, "judge spend")
        {
            guard.snapshot.settled_dollars = total;
            guard.snapshot.priced_tokens = next_tokens;
        }
        if let Some(path) = self.usage_path.as_deref() {
            if !self.persist_on_reset
                && let Some(parent) = path.parent()
            {
                let _ = ensure_dir_exists(parent);
            }
            let _ = persist_snapshot(path, &guard.snapshot);
        }
    }

    pub(super) fn reset(&self) -> Result<(), String> {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.generation = guard.generation.wrapping_add(1);
        guard.snapshot = ProxyUsageSnapshot::default();
        if let Some(path) = self.usage_path.as_deref() {
            if self.persist_on_reset {
                if let Some(parent) = path.parent() {
                    ensure_dir_exists(parent)?;
                }
                persist_snapshot(path, &guard.snapshot)?;
            } else {
                remove_file_if_exists(path)?;
            }
        }
        Ok(())
    }
}

pub(super) fn normalize_agent_request_body(
    provider: Provider,
    authoritative_builtin: bool,
    body: Vec<u8>,
) -> Result<Vec<u8>, &'static str> {
    if provider != Provider::OpenRouter && !authoritative_builtin {
        return Ok(body);
    }
    let Ok(mut parsed) = serde_json::from_slice::<Value>(&body) else {
        return Err("model request body must be valid JSON");
    };
    let Some(obj) = parsed.as_object_mut() else {
        return Err("model request body must be a JSON object");
    };
    if provider == Provider::OpenRouter && obj.get("stream") == Some(&Value::Bool(true)) {
        match obj.get_mut("stream_options") {
            None | Some(Value::Null) => {
                let mut opts = serde_json::Map::new();
                opts.insert("include_usage".to_owned(), Value::Bool(true));
                obj.insert("stream_options".to_owned(), Value::Object(opts));
            }
            Some(Value::Object(opts)) => {
                opts.insert("include_usage".to_owned(), Value::Bool(true));
            }
            Some(_) => {
                return Err("stream_options must be a JSON object");
            }
        }
        let Ok(rewritten) = serde_json::to_vec(&parsed) else {
            unreachable!("validated JSON object serializes");
        };
        return Ok(rewritten);
    }
    Ok(body)
}

#[derive(Default)]
struct OverflowWindow {
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl OverflowWindow {
    fn clear(&mut self) {
        self.head.clear();
        self.tail.clear();
    }

    fn is_empty(&self) -> bool {
        self.head.is_empty() && self.tail.is_empty()
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.head.len() < OVERFLOW_SAMPLE_BYTES {
            let take = (OVERFLOW_SAMPLE_BYTES - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
        }
        if bytes.len() >= OVERFLOW_SAMPLE_BYTES {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len() - OVERFLOW_SAMPLE_BYTES..]);
        } else {
            let total = self.tail.len() + bytes.len();
            if total > OVERFLOW_SAMPLE_BYTES {
                let drop_count = total - OVERFLOW_SAMPLE_BYTES;
                self.tail.drain(..drop_count);
            }
            self.tail.extend_from_slice(bytes);
        }
    }
}

fn is_unescaped_quote(bytes: &[u8], quote_idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut idx = quote_idx;
    while idx > 0 && bytes[idx - 1] == b'\\' {
        backslashes += 1;
        idx -= 1;
    }
    backslashes.is_multiple_of(2)
}

fn extract_balanced_json_object(bytes: &[u8], brace_start: usize) -> Option<&[u8]> {
    if bytes.get(brace_start).copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &byte) in bytes[brace_start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&bytes[brace_start..=brace_start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_usage_values_from_fragment(fragment: &[u8]) -> Vec<Value> {
    const NEEDLE: &[u8] = b"\"usage\"";
    let mut found = Vec::new();
    if fragment.len() < NEEDLE.len() {
        return found;
    }
    let mut pos = 0usize;
    while pos + NEEDLE.len() <= fragment.len() {
        let Some(rel) = fragment[pos..]
            .windows(NEEDLE.len())
            .position(|w| w == NEEDLE)
        else {
            break;
        };
        let match_idx = pos + rel;
        pos = match_idx + NEEDLE.len();
        if !is_unescaped_quote(fragment, match_idx) {
            continue;
        }
        let mut cursor = pos;
        while cursor < fragment.len() && matches!(fragment[cursor], b' ' | b'\t' | b'\r' | b'\n') {
            cursor += 1;
        }
        if fragment.get(cursor).copied() != Some(b':') {
            continue;
        }
        cursor += 1;
        while cursor < fragment.len() && matches!(fragment[cursor], b' ' | b'\t' | b'\r' | b'\n') {
            cursor += 1;
        }
        if let Some(obj_bytes) = extract_balanced_json_object(fragment, cursor)
            && let Ok(parsed) = serde_json::from_slice::<Value>(obj_bytes)
        {
            found.push(parsed);
            pos = cursor + obj_bytes.len();
        }
    }
    found
}

pub(super) fn sanitize_counts(
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
) -> TokenCounts {
    let cached = cached.min(input);
    let cache_write = cache_write.min(input - cached);
    TokenCounts {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_input_tokens: cache_write,
        output_tokens: output,
    }
}

fn extract_openai_usage(usage: &Value) -> Option<TokenCounts> {
    if !usage.is_object() {
        return None;
    }
    let has_input = usage.get("input_tokens").and_then(Value::as_u64).is_some();
    let has_output = usage.get("output_tokens").and_then(Value::as_u64).is_some();
    if !has_input && !has_output {
        return None;
    }
    let input = usage["input_tokens"].as_u64().unwrap_or(0);
    let cached = usage["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let output = usage["output_tokens"].as_u64().unwrap_or(0);
    Some(sanitize_counts(input, cached, 0, output))
}

#[derive(Default)]
struct AnthropicMeterState {
    uncached_input: Option<u64>,
    cache_creation_input: u64,
    cache_read_input: u64,
    output: Option<u64>,
    saw_usage: bool,
}

impl AnthropicMeterState {
    fn update(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        if let Some(value) = usage["input_tokens"].as_u64() {
            self.uncached_input = Some(value);
            self.saw_usage = true;
        }
        if let Some(value) = usage["cache_creation_input_tokens"].as_u64() {
            self.cache_creation_input = value;
            self.saw_usage = true;
        } else if let Some(cc) = usage.get("cache_creation").and_then(Value::as_object) {
            let mut sum: u64 = 0;
            let mut any = false;
            for val in cc.values() {
                if let Some(tokens) = val.as_u64() {
                    sum = sum.saturating_add(tokens);
                    any = true;
                }
            }
            if any {
                self.cache_creation_input = sum;
                self.saw_usage = true;
            }
        }
        if let Some(value) = usage["cache_read_input_tokens"].as_u64() {
            self.cache_read_input = value;
            self.saw_usage = true;
        }
        if let Some(value) = usage["output_tokens"].as_u64() {
            self.output = Some(value);
            self.saw_usage = true;
        }
    }

    fn finish(&self) -> Option<TokenCounts> {
        if !self.saw_usage {
            return None;
        }
        let uncached = self.uncached_input.unwrap_or(0);
        let total_input = uncached
            .saturating_add(self.cache_creation_input)
            .saturating_add(self.cache_read_input);
        let output = self.output.unwrap_or(0);
        Some(sanitize_counts(
            total_input,
            self.cache_read_input,
            self.cache_creation_input,
            output,
        ))
    }
}

fn extract_openrouter_usage(usage: &Value) -> Option<TokenCounts> {
    if !usage.is_object() {
        return None;
    }
    let has_prompt = usage.get("prompt_tokens").and_then(Value::as_u64).is_some();
    let has_completion = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .is_some();
    if !has_prompt && !has_completion {
        return None;
    }
    let input = usage["prompt_tokens"].as_u64().unwrap_or(0);
    let cached = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let cache_write = usage["prompt_tokens_details"]["cache_write_tokens"]
        .as_u64()
        .unwrap_or(0);
    let output = usage["completion_tokens"].as_u64().unwrap_or(0);
    Some(sanitize_counts(input, cached, cache_write, output))
}

fn extract_json_body_usage(provider: Provider, body: &[u8]) -> Option<TokenCounts> {
    let parsed: Value = serde_json::from_slice(body).ok()?;
    match provider {
        Provider::OpenAiResponses => extract_openai_usage(&parsed["usage"])
            .or_else(|| extract_openai_usage(&parsed["response"]["usage"])),
        Provider::Anthropic => {
            let mut state = AnthropicMeterState::default();
            state.update(&parsed["usage"]);
            state.finish()
        }
        Provider::OpenRouter => extract_openrouter_usage(&parsed["usage"]),
    }
}

fn pick_higher_counts(existing: Option<TokenCounts>, candidate: TokenCounts) -> TokenCounts {
    match existing {
        None => candidate,
        Some(prev) => {
            let prev_total = prev.input_tokens.saturating_add(prev.output_tokens);
            let cand_total = candidate
                .input_tokens
                .saturating_add(candidate.output_tokens);
            if cand_total >= prev_total {
                candidate
            } else {
                prev
            }
        }
    }
}

fn extract_overflow_window_usage(
    provider: Provider,
    window: &OverflowWindow,
) -> Option<TokenCounts> {
    let mut anthropic_state = AnthropicMeterState::default();
    let mut best: Option<TokenCounts> = None;
    for fragment in [&window.head, &window.tail] {
        for usage in extract_usage_values_from_fragment(fragment) {
            match provider {
                Provider::OpenAiResponses => {
                    if let Some(counts) = extract_openai_usage(&usage) {
                        best = Some(pick_higher_counts(best, counts));
                    }
                }
                Provider::Anthropic => {
                    anthropic_state.update(&usage);
                }
                Provider::OpenRouter => {
                    if let Some(counts) = extract_openrouter_usage(&usage) {
                        best = Some(pick_higher_counts(best, counts));
                    }
                }
            }
        }
    }
    match provider {
        Provider::Anthropic => anthropic_state.finish(),
        Provider::OpenAiResponses | Provider::OpenRouter => best,
    }
}

enum SseProviderState {
    OpenAiResponses(Option<TokenCounts>),
    Anthropic(AnthropicMeterState),
    OpenRouter(Option<TokenCounts>),
}

impl SseProviderState {
    fn new(provider: Provider) -> Self {
        match provider {
            Provider::OpenAiResponses => Self::OpenAiResponses(None),
            Provider::Anthropic => Self::Anthropic(AnthropicMeterState::default()),
            Provider::OpenRouter => Self::OpenRouter(None),
        }
    }

    fn on_event(&mut self, data: &str) {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        match self {
            Self::OpenAiResponses(latest) => {
                if matches!(
                    event["type"].as_str(),
                    Some("response.completed" | "response.incomplete" | "response.failed")
                ) && let Some(counts) = extract_openai_usage(&event["response"]["usage"])
                    .or_else(|| extract_openai_usage(&event["usage"]))
                {
                    *latest = Some(counts);
                }
            }
            Self::Anthropic(state) => match event["type"].as_str() {
                Some("message_start") => state.update(&event["message"]["usage"]),
                Some("message_delta") => state.update(&event["usage"]),
                _ => {}
            },
            Self::OpenRouter(latest) => {
                if let Some(counts) = extract_openrouter_usage(&event["usage"]) {
                    *latest = Some(counts);
                }
            }
        }
    }

    fn on_overflow_window(&mut self, window: &OverflowWindow) {
        match self {
            Self::OpenAiResponses(latest) => {
                if let Some(counts) =
                    extract_overflow_window_usage(Provider::OpenAiResponses, window)
                {
                    *latest = Some(pick_higher_counts(*latest, counts));
                }
            }
            Self::Anthropic(state) => {
                for fragment in [&window.head, &window.tail] {
                    for usage in extract_usage_values_from_fragment(fragment) {
                        state.update(&usage);
                    }
                }
            }
            Self::OpenRouter(latest) => {
                if let Some(counts) = extract_overflow_window_usage(Provider::OpenRouter, window) {
                    *latest = Some(pick_higher_counts(*latest, counts));
                }
            }
        }
    }

    fn current(&self) -> Option<TokenCounts> {
        match self {
            Self::OpenAiResponses(latest) | Self::OpenRouter(latest) => *latest,
            Self::Anthropic(state) => state.finish(),
        }
    }
}

struct SseMeter {
    provider: Provider,
    provider_state: SseProviderState,
    line_buf: Vec<u8>,
    line_overflowed: bool,
    line_is_data: bool,
    data_buf: String,
    event_overflowed: bool,
    overflow_window: OverflowWindow,
    saw_sse_data: bool,
    fallback_raw: Vec<u8>,
    fallback_overflowed: bool,
    fallback_window: OverflowWindow,
}

impl SseMeter {
    fn new(provider: Provider) -> Self {
        Self {
            provider,
            provider_state: SseProviderState::new(provider),
            line_buf: Vec::new(),
            line_overflowed: false,
            line_is_data: false,
            data_buf: String::new(),
            event_overflowed: false,
            overflow_window: OverflowWindow::default(),
            saw_sse_data: false,
            fallback_raw: Vec::new(),
            fallback_overflowed: false,
            fallback_window: OverflowWindow::default(),
        }
    }

    fn dispatch_event(&mut self) {
        if self.event_overflowed {
            if !self.overflow_window.is_empty() {
                self.provider_state
                    .on_overflow_window(&self.overflow_window);
            }
        } else if !self.data_buf.is_empty() {
            self.provider_state.on_event(&self.data_buf);
        }
        self.data_buf.clear();
        self.event_overflowed = false;
        self.overflow_window.clear();
    }

    fn process_line(&mut self, raw_line: &[u8]) {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            self.dispatch_event();
            return;
        }
        if line.starts_with(b":") {
            return;
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            self.saw_sse_data = true;
            if self.event_overflowed {
                self.overflow_window.push(b"\n");
                self.overflow_window.push(rest);
                return;
            }
            let Ok(text) = std::str::from_utf8(rest) else {
                self.event_overflowed = true;
                self.overflow_window.push(self.data_buf.as_bytes());
                self.overflow_window.push(rest);
                self.data_buf.clear();
                return;
            };
            let payload = text.trim_start();
            let extra = usize::from(!self.data_buf.is_empty()) + payload.len();
            if self.data_buf.len().saturating_add(extra) > MAX_SSE_EVENT_BYTES {
                self.event_overflowed = true;
                self.overflow_window.push(self.data_buf.as_bytes());
                if !self.data_buf.is_empty() {
                    self.overflow_window.push(b"\n");
                }
                self.overflow_window.push(payload.as_bytes());
                self.data_buf.clear();
                return;
            }
            if !self.data_buf.is_empty() {
                self.data_buf.push('\n');
            }
            self.data_buf.push_str(payload);
        }
    }

    fn enter_line_overflow(&mut self, extra: &[u8]) {
        let was_data = if !self.line_overflowed {
            let combined_starts_data = if self.line_buf.len() >= 5 {
                self.line_buf.starts_with(b"data:")
            } else {
                let mut prefix = self.line_buf.clone();
                let need = (5 - prefix.len()).min(extra.len());
                prefix.extend_from_slice(&extra[..need]);
                prefix.starts_with(b"data:")
            };
            if combined_starts_data {
                self.saw_sse_data = true;
                if !self.event_overflowed && !self.data_buf.is_empty() {
                    self.overflow_window.push(self.data_buf.as_bytes());
                    self.overflow_window.push(b"\n");
                    self.data_buf.clear();
                }
                self.event_overflowed = true;
                if self.line_buf.len() >= 5 {
                    self.overflow_window.push(&self.line_buf[5..]);
                } else {
                    self.overflow_window.push(&self.line_buf);
                }
            }
            self.line_buf.clear();
            self.line_overflowed = true;
            self.line_is_data = combined_starts_data;
            combined_starts_data
        } else {
            self.line_is_data
        };
        if was_data {
            self.overflow_window.push(extra);
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        if !self.saw_sse_data {
            if !self.fallback_overflowed {
                if self.fallback_raw.len().saturating_add(chunk.len()) <= MAX_FALLBACK_RAW_BYTES {
                    self.fallback_raw.extend_from_slice(chunk);
                } else {
                    self.fallback_window.push(&self.fallback_raw);
                    self.fallback_window.push(chunk);
                    self.fallback_raw.clear();
                    self.fallback_overflowed = true;
                }
            } else {
                self.fallback_window.push(chunk);
            }
        } else if !self.fallback_raw.is_empty() || !self.fallback_window.is_empty() {
            self.fallback_raw.clear();
            self.fallback_window.clear();
            self.fallback_overflowed = true;
        }

        let mut slice = chunk;
        while !slice.is_empty() {
            if let Some(nl_pos) = slice.iter().position(|byte| *byte == b'\n') {
                let part = &slice[..nl_pos];
                if self.line_overflowed
                    || self.line_buf.len().saturating_add(part.len()) > MAX_SSE_LINE_BYTES
                {
                    let part_no_cr = part.strip_suffix(b"\r").unwrap_or(part);
                    self.enter_line_overflow(part_no_cr);
                    self.line_overflowed = false;
                    self.line_is_data = false;
                } else if self.line_buf.is_empty() {
                    self.process_line(part);
                } else {
                    let mut owned = std::mem::take(&mut self.line_buf);
                    owned.extend_from_slice(part);
                    self.process_line(&owned);
                }
                slice = &slice[nl_pos + 1..];
            } else {
                if self.line_overflowed
                    || self.line_buf.len().saturating_add(slice.len()) > MAX_SSE_LINE_BYTES
                {
                    self.enter_line_overflow(slice);
                } else {
                    self.line_buf.extend_from_slice(slice);
                }
                break;
            }
        }
    }

    fn current(&self) -> Option<TokenCounts> {
        self.provider_state.current()
    }

    fn finalize(&mut self) -> Option<TokenCounts> {
        if self.line_overflowed {
            self.line_overflowed = false;
            self.line_is_data = false;
        } else if !self.line_buf.is_empty() {
            let owned = std::mem::take(&mut self.line_buf);
            self.process_line(&owned);
        }
        self.dispatch_event();
        if let Some(counts) = self.provider_state.current() {
            return Some(counts);
        }
        if !self.saw_sse_data {
            if !self.fallback_overflowed && !self.fallback_raw.is_empty() {
                return extract_json_body_usage(self.provider, &self.fallback_raw);
            }
            if self.fallback_overflowed && !self.fallback_window.is_empty() {
                return extract_overflow_window_usage(self.provider, &self.fallback_window);
            }
        }
        None
    }
}

enum MeterBody {
    Json {
        provider: Provider,
        buf: Vec<u8>,
        overflowed: bool,
        window: OverflowWindow,
    },
    Sse(Box<SseMeter>),
}

pub(super) struct ResponseMeter {
    body: MeterBody,
    committed: TokenCounts,
}

impl ResponseMeter {
    pub(super) fn new(provider: Provider, content_type: Option<&str>) -> Self {
        let is_json = content_type.is_some_and(|raw| raw.to_ascii_lowercase().contains("json"));
        let body = if is_json {
            MeterBody::Json {
                provider,
                buf: Vec::new(),
                overflowed: false,
                window: OverflowWindow::default(),
            }
        } else {
            MeterBody::Sse(Box::new(SseMeter::new(provider)))
        };
        Self {
            body,
            committed: TokenCounts::default(),
        }
    }

    fn take_available_delta(&mut self, now: TokenCounts) -> Option<(TokenCounts, u64)> {
        let d_cached = now
            .cached_input_tokens
            .saturating_sub(self.committed.cached_input_tokens);
        let d_cw = now
            .cache_write_input_tokens
            .saturating_sub(self.committed.cache_write_input_tokens);
        let raw_d_in = now.input_tokens.saturating_sub(self.committed.input_tokens);
        let d_in = raw_d_in.max(d_cached.saturating_add(d_cw));
        let d_out = now
            .output_tokens
            .saturating_sub(self.committed.output_tokens);
        let delta = sanitize_counts(d_in, d_cached, d_cw, d_out);
        if delta == TokenCounts::default() {
            return None;
        }
        let peak = now.input_tokens.saturating_add(now.output_tokens);
        self.committed = add_clamped_tokens(self.committed, delta);
        Some((delta, peak))
    }

    pub(super) fn feed_delta(&mut self, chunk: &[u8]) -> Option<(TokenCounts, u64)> {
        match &mut self.body {
            MeterBody::Json {
                buf,
                overflowed,
                window,
                ..
            } => {
                if !*overflowed {
                    if buf.len().saturating_add(chunk.len()) <= MAX_JSON_METER_BYTES {
                        buf.extend_from_slice(chunk);
                    } else {
                        window.push(buf);
                        window.push(chunk);
                        buf.clear();
                        *overflowed = true;
                    }
                } else {
                    window.push(chunk);
                }
                None
            }
            MeterBody::Sse(sse) => {
                sse.feed(chunk);
                sse.current().and_then(|now| self.take_available_delta(now))
            }
        }
    }

    pub(super) fn finish_delta(mut self) -> (Option<TokenCounts>, Option<(TokenCounts, u64)>) {
        let final_counts = match &mut self.body {
            MeterBody::Json {
                provider,
                buf,
                overflowed,
                window,
            } => {
                if !*overflowed {
                    extract_json_body_usage(*provider, buf)
                } else {
                    extract_overflow_window_usage(*provider, window)
                }
            }
            MeterBody::Sse(sse) => sse.finalize(),
        };
        let delta = final_counts.and_then(|now| self.take_available_delta(now));
        (final_counts, delta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_byte_by_byte(
        provider: Provider,
        content_type: Option<&str>,
        payload: &[u8],
    ) -> Option<TokenCounts> {
        let mut meter = ResponseMeter::new(provider, content_type);
        for byte in payload {
            let _ = meter.feed_delta(std::slice::from_ref(byte));
        }
        meter.finish_delta().0
    }

    #[test]
    fn meters_openai_anthropic_and_openrouter_sse_and_json() {
        let openai_sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":400},\"output_tokens\":250}}}\n\n"
        );
        assert_eq!(
            feed_byte_by_byte(
                Provider::OpenAiResponses,
                Some("text/event-stream"),
                openai_sse.as_bytes()
            ),
            Some(TokenCounts {
                input_tokens: 1000,
                cached_input_tokens: 400,
                cache_write_input_tokens: 0,
                output_tokens: 250,
            })
        );

        let ant_sse = concat!(
            "event: message_start\r\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":200,\"cache_creation\":{\"ephemeral_5m_input_tokens\":350,\"ephemeral_1h_input_tokens\":150},\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\r\n\r\n",
            "event: message_delta\r\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":85}}\r\n\r\n",
            "event: message_stop\r\n",
            "data: {\"type\":\"message_stop\"}\r\n\r\n"
        );
        assert_eq!(
            feed_byte_by_byte(
                Provider::Anthropic,
                Some("text/event-stream"),
                ant_sse.as_bytes()
            ),
            Some(TokenCounts {
                input_tokens: 1000,
                cached_input_tokens: 300,
                cache_write_input_tokens: 500,
                output_tokens: 85,
            })
        );

        let ant_json = br#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"cache_creation_input_tokens":400,"cache_read_input_tokens":500,"output_tokens":50}}"#;
        assert_eq!(
            feed_byte_by_byte(Provider::Anthropic, Some("application/json"), ant_json),
            Some(TokenCounts {
                input_tokens: 1000,
                cached_input_tokens: 500,
                cache_write_input_tokens: 400,
                output_tokens: 50,
            })
        );

        let or_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":800,\"prompt_tokens_details\":{\"cached_tokens\":300,\"cache_write_tokens\":200},\"completion_tokens\":120}}\n\n",
            "data: [DONE]\n\n"
        );
        assert_eq!(
            feed_byte_by_byte(
                Provider::OpenRouter,
                Some("text/event-stream"),
                or_sse.as_bytes()
            ),
            Some(TokenCounts {
                input_tokens: 800,
                cached_input_tokens: 300,
                cache_write_input_tokens: 200,
                output_tokens: 120,
            })
        );

        let malformed_json =
            br#"{"usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":900,"cache_write_tokens":900},"completion_tokens":5}}"#;
        assert_eq!(
            feed_byte_by_byte(
                Provider::OpenRouter,
                Some("application/json"),
                malformed_json
            ),
            Some(TokenCounts {
                input_tokens: 100,
                cached_input_tokens: 100,
                cache_write_input_tokens: 0,
                output_tokens: 5,
            })
        );
    }

    #[test]
    fn recovers_usage_from_oversized_5mib_sse_line_and_oversized_json_body() {
        let mut huge_sse = Vec::with_capacity(5 * 1024 * 1024 + 512);
        huge_sse.extend_from_slice(
            b"data: {\"type\":\"response.completed\",\"response\":{\"instructions\":\"",
        );
        huge_sse.resize(huge_sse.len() + 5 * 1024 * 1024, b' ');
        huge_sse.extend_from_slice(
            b"\\\"usage\\\":{\\\"input_tokens\\\":0,\\\"output_tokens\\\":0}\",\"usage\":{\"input_tokens\":55000,\"input_tokens_details\":{\"cached_tokens\":5000},\"output_tokens\":1200}}}\n\n",
        );
        let mut meter = ResponseMeter::new(Provider::OpenAiResponses, Some("text/event-stream"));
        for chunk in huge_sse.chunks(16_384) {
            let _ = meter.feed_delta(chunk);
        }
        assert_eq!(
            meter.finish_delta().0,
            Some(TokenCounts {
                input_tokens: 55000,
                cached_input_tokens: 5000,
                cache_write_input_tokens: 0,
                output_tokens: 1200,
            })
        );

        let mut huge_json = Vec::with_capacity(17 * 1024 * 1024);
        huge_json.extend_from_slice(b"{\"output_text\":\"");
        huge_json.resize(huge_json.len() + 17 * 1024 * 1024, b'x');
        huge_json.extend_from_slice(
            b"\",\"usage\":{\"input_tokens\":42000,\"input_tokens_details\":{\"cached_tokens\":2000},\"output_tokens\":900}}",
        );
        let mut jmeter = ResponseMeter::new(Provider::OpenAiResponses, Some("application/json"));
        for chunk in huge_json.chunks(65_536) {
            let _ = jmeter.feed_delta(chunk);
        }
        assert_eq!(
            jmeter.finish_delta().0,
            Some(TokenCounts {
                input_tokens: 42000,
                cached_input_tokens: 2000,
                cache_write_input_tokens: 0,
                output_tokens: 900,
            })
        );
    }

    #[test]
    fn detect_non_2xx_usage_limit_matches_provider_quota_rules() {
        assert_eq!(
            detect_non_2xx_usage_limit(
                Provider::OpenAiResponses,
                429,
                br#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"team quota hit"}}"#,
            ),
            Some("team quota hit".to_owned())
        );
        assert_eq!(
            detect_non_2xx_usage_limit(
                Provider::OpenAiResponses,
                429,
                br#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
            ),
            None
        );
        assert_eq!(
            detect_non_2xx_usage_limit(
                Provider::Anthropic,
                402,
                br#"{"error":{"message":"billing limit"}}"#,
            ),
            Some("billing limit".to_owned())
        );
        assert_eq!(
            detect_non_2xx_usage_limit(
                Provider::Anthropic,
                429,
                br#"{"error":{"message":"rate limit"}}"#,
            ),
            None
        );
        assert_eq!(
            detect_non_2xx_usage_limit(
                Provider::OpenRouter,
                402,
                br#"{"error":{"code":402,"message":"Insufficient credits."}}"#,
            ),
            Some("Insufficient credits.".to_owned())
        );
    }
}
