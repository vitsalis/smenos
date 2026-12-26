use super::metering::{SlotUsageLedger, add_clamped_tokens, detect_non_2xx_usage_limit};
use crate::config::{Prices, Provider};
use crate::spend::TokenCounts;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_RETAINED_JUDGE_INVOCATIONS: usize = 64;
const BYTES_PER_CONSERVATIVE_TOKEN: u64 = 3;
const IN_FLIGHT_POLL_SLICE: Duration = Duration::from_millis(200);
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const ERROR_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BODY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const PROXY_ERROR_HEADER: &str = "X-Smenos-Proxy-Error";
const JUDGE_PERSIST_METERING_ERROR: &str = "failed to persist authoritative judge usage ledger";
pub(super) const HEADER_END: &[u8] = b"\r\n\r\n";

fn budget_cap_reached(spent: f64, budget_dollars: f64) -> bool {
    if !spent.is_finite() || spent < 0.0 {
        return true;
    }
    if !budget_dollars.is_finite() {
        return budget_dollars <= 0.0;
    }
    if budget_dollars <= 0.0 {
        return true;
    }
    let tolerance = budget_dollars.max(spent) * (16.0 * f64::EPSILON);
    spent + tolerance >= budget_dollars
}

struct JudgeBudgetState {
    budget_dollars: f64,
    budget_exceeded: bool,
}

pub(super) struct SharedJudgeState {
    ledger: SlotUsageLedger,
    prices: Prices,
    expected_model: String,
    budget: Mutex<JudgeBudgetState>,
}

impl SharedJudgeState {
    pub(super) fn new(
        ledger: SlotUsageLedger,
        prices: Prices,
        expected_model: String,
        budget_dollars: f64,
    ) -> Self {
        let initial_exceeded = match ledger.persisted_spent_dollars(&prices) {
            Some(spent) => budget_cap_reached(spent.unwrap_or(f64::INFINITY), budget_dollars),
            None => false,
        };
        Self {
            ledger,
            prices,
            expected_model,
            budget: Mutex::new(JudgeBudgetState {
                budget_dollars,
                budget_exceeded: initial_exceeded,
            }),
        }
    }

    pub(super) fn expected_model(&self) -> &str {
        &self.expected_model
    }

    pub(super) fn total_tokens(&self) -> TokenCounts {
        self.ledger.tokens()
    }

    pub(super) fn spent_dollars(&self) -> Result<f64, String> {
        self.ledger.spent_dollars(&self.prices)
    }

    pub(super) fn ensure_persisted(&self) -> Result<(), String> {
        self.ledger.ensure_persisted()
    }

    fn compute_budget_exceeded(&self, budget_dollars: f64) -> bool {
        match self.ledger.persisted_spent_dollars(&self.prices) {
            Some(spent) => budget_cap_reached(spent.unwrap_or(f64::INFINITY), budget_dollars),
            None => false,
        }
    }

    pub(super) fn record_tokens(
        &self,
        delta: TokenCounts,
        peak_context: u64,
    ) -> Result<(), String> {
        if delta == TokenCounts::default() {
            return Ok(());
        }
        let persist_result =
            self.ledger
                .record_priced_with_peak(0, delta, peak_context, &self.prices);
        let mut guard = match self.budget.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.budget_exceeded = self.compute_budget_exceeded(guard.budget_dollars);
        persist_result
    }

    pub(super) fn set_budget_dollars(&self, budget_dollars: f64) {
        let mut guard = match self.budget.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.budget_dollars = budget_dollars;
        guard.budget_exceeded = self.compute_budget_exceeded(budget_dollars);
    }

    pub(super) fn is_budget_exceeded(&self) -> bool {
        let mut guard = match self.budget.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let exceeded = self.compute_budget_exceeded(guard.budget_dollars);
        guard.budget_exceeded = exceeded;
        exceeded
    }
}

#[derive(Default)]
struct ActiveJudgeRequest {
    request_bytes: u64,
    response_bytes: u64,
    committed: TokenCounts,
    paid_to_shared: TokenCounts,
}

#[derive(Default)]
struct InvocationMeter {
    tokens: TokenCounts,
    quota_error: Option<String>,
    metering_error: Option<String>,
    active_requests: BTreeMap<u64, ActiveJudgeRequest>,
}

fn conservative_estimate(request_bytes: u64, response_bytes: u64) -> TokenCounts {
    TokenCounts {
        input_tokens: (request_bytes / BYTES_PER_CONSERVATIVE_TOKEN).max(1),
        cached_input_tokens: 0,
        cache_write_input_tokens: 0,
        output_tokens: (response_bytes / BYTES_PER_CONSERVATIVE_TOKEN).max(1),
    }
}

pub(super) enum InFlightAcquireError {
    Shutdown,
    InvocationEnded,
    Timeout,
}

pub(super) struct JudgeSlotInFlightGuard<'a> {
    gate: &'a (Mutex<bool>, Condvar),
}

impl Drop for JudgeSlotInFlightGuard<'_> {
    fn drop(&mut self) {
        let (lock, cvar) = self.gate;
        let mut busy = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *busy = false;
        cvar.notify_one();
    }
}

pub(super) struct JudgeSlotState {
    pub(super) shared: Arc<SharedJudgeState>,
    invocation_seq: AtomicU64,
    active_invocation: AtomicU64,
    request_seq: AtomicU64,
    invocations: Mutex<BTreeMap<u64, InvocationMeter>>,
    in_flight_gate: (Mutex<bool>, Condvar),
}

pub(super) struct FinalizeJudgeRequest<'a> {
    pub(super) invocation_id: u64,
    pub(super) req_id: u64,
    pub(super) is_2xx: bool,
    pub(super) saw_usage: bool,
    pub(super) final_delta: Option<(TokenCounts, u64)>,
    pub(super) provider: Provider,
    pub(super) status_code: u16,
    pub(super) error_bytes: Option<&'a [u8]>,
}

impl JudgeSlotState {
    pub(super) fn new(shared: Arc<SharedJudgeState>) -> Self {
        Self {
            shared,
            invocation_seq: AtomicU64::new(0),
            active_invocation: AtomicU64::new(0),
            request_seq: AtomicU64::new(0),
            invocations: Mutex::new(BTreeMap::new()),
            in_flight_gate: (Mutex::new(false), Condvar::new()),
        }
    }

    fn notify_in_flight_waiters(&self) {
        let (lock, cvar) = &self.in_flight_gate;
        let _guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        cvar.notify_all();
    }

    pub(super) fn active_invocation_id(&self) -> u64 {
        self.active_invocation.load(Ordering::SeqCst)
    }

    pub(super) fn is_invocation_active(&self, invocation_id: u64) -> bool {
        invocation_id != 0 && self.active_invocation.load(Ordering::SeqCst) == invocation_id
    }

    pub(super) fn deactivate_active_invocation(&self) {
        self.active_invocation.store(0, Ordering::SeqCst);
        self.notify_in_flight_waiters();
    }

    pub(super) fn end_invocation(&self, invocation_id: u64) -> bool {
        if invocation_id == 0 {
            return false;
        }
        let ended = self
            .active_invocation
            .compare_exchange(invocation_id, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if ended {
            self.notify_in_flight_waiters();
        }
        ended
    }

    pub(super) fn acquire_in_flight(
        &self,
        invocation_id: u64,
        timeout: Duration,
        shutdown: &AtomicBool,
    ) -> Result<JudgeSlotInFlightGuard<'_>, InFlightAcquireError> {
        let deadline = Instant::now().checked_add(timeout);
        let (lock, cvar) = &self.in_flight_gate;
        let mut busy = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if shutdown.load(Ordering::Relaxed) {
            return Err(InFlightAcquireError::Shutdown);
        }
        if !self.is_invocation_active(invocation_id) {
            return Err(InFlightAcquireError::InvocationEnded);
        }
        while *busy {
            if shutdown.load(Ordering::Relaxed) {
                return Err(InFlightAcquireError::Shutdown);
            }
            if !self.is_invocation_active(invocation_id) {
                return Err(InFlightAcquireError::InvocationEnded);
            }
            let wait_for = match deadline {
                Some(limit) => {
                    let Some(remaining) = limit.checked_duration_since(Instant::now()) else {
                        return Err(InFlightAcquireError::Timeout);
                    };
                    if remaining.is_zero() {
                        return Err(InFlightAcquireError::Timeout);
                    }
                    remaining.min(IN_FLIGHT_POLL_SLICE)
                }
                None => IN_FLIGHT_POLL_SLICE,
            };
            busy = match cvar.wait_timeout(busy, wait_for) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        if shutdown.load(Ordering::Relaxed) {
            return Err(InFlightAcquireError::Shutdown);
        }
        if !self.is_invocation_active(invocation_id) {
            return Err(InFlightAcquireError::InvocationEnded);
        }
        *busy = true;
        Ok(JudgeSlotInFlightGuard {
            gate: &self.in_flight_gate,
        })
    }

    pub(super) fn begin_invocation(&self) -> u64 {
        let id = self.invocation_seq.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut map = match self.invocations.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.insert(id, InvocationMeter::default());
            while map.len() > MAX_RETAINED_JUDGE_INVOCATIONS {
                let _ = map.pop_first();
            }
        }
        self.active_invocation.store(id, Ordering::SeqCst);
        self.notify_in_flight_waiters();
        id
    }

    pub(super) fn current_invocation_id(&self) -> u64 {
        self.invocation_seq.load(Ordering::SeqCst)
    }

    fn record_metering_error_if_absent(&self, invocation_id: u64, message: String) {
        let mut map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meter) = map.get_mut(&invocation_id)
            && meter.metering_error.is_none()
        {
            meter.metering_error = Some(message);
        }
    }

    pub(super) fn begin_upstream_request(&self, invocation_id: u64, request_bytes: u64) -> u64 {
        let req_id = self.request_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let meter = map.entry(invocation_id).or_default();
        meter.active_requests.insert(
            req_id,
            ActiveJudgeRequest {
                request_bytes,
                response_bytes: 0,
                committed: TokenCounts::default(),
                paid_to_shared: TokenCounts::default(),
            },
        );
        while map.len() > MAX_RETAINED_JUDGE_INVOCATIONS {
            let Some((&oldest_key, _)) = map.first_key_value() else {
                break;
            };
            if oldest_key == invocation_id {
                break;
            }
            let _ = map.pop_first();
        }
        req_id
    }

    pub(super) fn abort_upstream_request(&self, invocation_id: u64, req_id: u64) {
        let mut map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meter) = map.get_mut(&invocation_id) {
            let _ = meter.active_requests.remove(&req_id);
        }
    }

    pub(super) fn on_response_chunk(
        &self,
        invocation_id: u64,
        req_id: u64,
        chunk_bytes: usize,
        delta: Option<(TokenCounts, u64)>,
    ) -> Result<(), ()> {
        let mut to_record: Option<(TokenCounts, u64)> = None;
        {
            let mut map = match self.invocations.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(meter) = map.get_mut(&invocation_id) {
                if let Some(req) = meter.active_requests.get_mut(&req_id) {
                    req.response_bytes = req.response_bytes.saturating_add(chunk_bytes as u64);
                    if let Some((d, peak)) = delta {
                        req.committed = add_clamped_tokens(req.committed, d);
                        let unpaid = req.committed.saturating_delta_from(req.paid_to_shared);
                        if unpaid != TokenCounts::default() {
                            req.paid_to_shared = add_clamped_tokens(req.paid_to_shared, unpaid);
                            meter.tokens = add_clamped_tokens(meter.tokens, unpaid);
                            to_record = Some((unpaid, peak));
                        }
                    }
                } else if let Some((d, peak)) = delta {
                    meter.tokens = add_clamped_tokens(meter.tokens, d);
                    to_record = Some((d, peak));
                }
            } else if let Some((d, peak)) = delta {
                to_record = Some((d, peak));
            }
        }
        if let Some((unpaid, peak)) = to_record
            && self.shared.record_tokens(unpaid, peak).is_err()
        {
            self.record_metering_error_if_absent(
                invocation_id,
                JUDGE_PERSIST_METERING_ERROR.to_owned(),
            );
            return Err(());
        }
        Ok(())
    }

    pub(super) fn finalize_upstream_request(
        &self,
        fin: FinalizeJudgeRequest<'_>,
    ) -> Result<(), ()> {
        let FinalizeJudgeRequest {
            invocation_id,
            req_id,
            is_2xx,
            saw_usage,
            final_delta,
            provider,
            status_code,
            error_bytes,
        } = fin;
        let mut persisted = true;
        if final_delta.is_some()
            && self
                .on_response_chunk(invocation_id, req_id, 0, final_delta)
                .is_err()
        {
            persisted = false;
        }
        let quota_msg = if !is_2xx {
            error_bytes.and_then(|bytes| detect_non_2xx_usage_limit(provider, status_code, bytes))
        } else {
            None
        };
        let mut fallback_record: Option<(TokenCounts, u64)> = None;
        {
            let mut map = match self.invocations.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(meter) = map.get_mut(&invocation_id) {
                if let Some(req) = meter.active_requests.remove(&req_id)
                    && is_2xx
                    && !saw_usage
                    && req.committed == TokenCounts::default()
                {
                    let est = conservative_estimate(req.request_bytes, req.response_bytes);
                    let unpaid = est.saturating_delta_from(req.paid_to_shared);
                    if unpaid != TokenCounts::default() {
                        let peak = est.input_tokens.saturating_add(est.output_tokens);
                        meter.tokens = add_clamped_tokens(meter.tokens, unpaid);
                        fallback_record = Some((unpaid, peak));
                    }
                    if meter.metering_error.is_none() {
                        meter.metering_error = Some(
                            "judge model returned a 2xx response without token usage metadata"
                                .to_owned(),
                        );
                    }
                }
                if let Some(msg) = quota_msg
                    && meter.quota_error.is_none()
                {
                    meter.quota_error = Some(msg);
                }
            } else if is_2xx && !saw_usage {
                let est = conservative_estimate(1, 1);
                let peak = est.input_tokens.saturating_add(est.output_tokens);
                fallback_record = Some((est, peak));
            }
        }
        if let Some((unpaid, peak)) = fallback_record
            && self.shared.record_tokens(unpaid, peak).is_err()
        {
            self.record_metering_error_if_absent(
                invocation_id,
                JUDGE_PERSIST_METERING_ERROR.to_owned(),
            );
            persisted = false;
        }
        let _ = self.shared.is_budget_exceeded();
        if persisted { Ok(()) } else { Err(()) }
    }

    fn settle_in_flight_for_invocation(&self, invocation_id: u64) {
        let mut to_record: Vec<(TokenCounts, u64)> = Vec::new();
        {
            let mut map = match self.invocations.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(meter) = map.get_mut(&invocation_id) {
                let mut saw_unmetered_in_flight = false;
                for req in meter.active_requests.values_mut() {
                    if req.committed == TokenCounts::default() {
                        saw_unmetered_in_flight = true;
                        let est = conservative_estimate(req.request_bytes, req.response_bytes);
                        let unpaid = est.saturating_delta_from(req.paid_to_shared);
                        if unpaid != TokenCounts::default() {
                            req.paid_to_shared = add_clamped_tokens(req.paid_to_shared, unpaid);
                            meter.tokens = add_clamped_tokens(meter.tokens, unpaid);
                            let peak = est.input_tokens.saturating_add(est.output_tokens);
                            to_record.push((unpaid, peak));
                        }
                    }
                }
                if saw_unmetered_in_flight && meter.metering_error.is_none() {
                    meter.metering_error = Some(
                        "judge exited before an in-flight model request reported token usage"
                            .to_owned(),
                    );
                }
            }
        }
        for (unpaid, peak) in to_record {
            if self.shared.record_tokens(unpaid, peak).is_err() {
                self.record_metering_error_if_absent(
                    invocation_id,
                    JUDGE_PERSIST_METERING_ERROR.to_owned(),
                );
            }
        }
    }

    pub(super) fn take_invocation_quota_error(&self, invocation_id: u64) -> Option<String> {
        self.settle_in_flight_for_invocation(invocation_id);
        let mut map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.get_mut(&invocation_id)
            .and_then(|meter| meter.quota_error.take())
    }

    pub(super) fn take_invocation_metering_error(&self, invocation_id: u64) -> Option<String> {
        self.settle_in_flight_for_invocation(invocation_id);
        let mut map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.get_mut(&invocation_id)
            .and_then(|meter| meter.metering_error.take())
    }

    pub(super) fn invocation_tokens(&self, invocation_id: u64) -> TokenCounts {
        self.settle_in_flight_for_invocation(invocation_id);
        let map = match self.invocations.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.get(&invocation_id)
            .map_or_else(TokenCounts::default, |meter| meter.tokens)
    }

    pub(super) fn latest_invocation_tokens(&self) -> TokenCounts {
        let id = self.current_invocation_id();
        if id == 0 {
            return TokenCounts::default();
        }
        self.invocation_tokens(id)
    }
}

pub(super) fn validate_and_normalize_judge_request_body(
    provider: Provider,
    expected_model: &str,
    body: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let Ok(mut parsed) = serde_json::from_slice::<Value>(&body) else {
        return Err("judge model request body must be valid JSON".to_owned());
    };
    let Some(obj) = parsed.as_object_mut() else {
        return Err("judge model request body must be a JSON object".to_owned());
    };
    let mut needs_rewrite = false;
    match obj.get("model") {
        Some(Value::String(model)) if model == expected_model => {}
        Some(Value::String(_)) => {
            return Err(format!(
                "judge proxy requires model {expected_model:?}; omit \"model\" or set it to {expected_model:?}"
            ));
        }
        Some(Value::Null) | None => {
            obj.insert("model".to_owned(), Value::String(expected_model.to_owned()));
            needs_rewrite = true;
        }
        Some(_) => {
            return Err("judge proxy requires string \"model\" field".to_owned());
        }
    }
    match obj.get("service_tier") {
        None | Some(Value::Null) => {}
        Some(Value::String(tier)) if tier == "auto" || tier == "default" => {}
        Some(_) => {
            return Err("judge proxy only permits \"auto\" or \"default\" service_tier".to_owned());
        }
    }
    match obj.get("background") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(_) => {
            return Err("judge proxy does not permit background requests".to_owned());
        }
    }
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
                return Err("stream_options must be a JSON object".to_owned());
            }
        }
        needs_rewrite = true;
    }
    if needs_rewrite {
        let Ok(rewritten) = serde_json::to_vec(&parsed) else {
            unreachable!("validated JSON object serializes");
        };
        return Ok(rewritten);
    }
    Ok(body)
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

pub(super) fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_tchar)
}

pub(super) fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (byte >= 0x20 && byte != 0x7f))
}

pub(super) fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(HEADER_END.len())
        .position(|window| window == HEADER_END)
}

pub(super) fn is_valid_method(method: &str) -> bool {
    !method.is_empty()
        && method
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'-')
}

pub(super) enum BodyFraming {
    None,
    ContentLength(u64),
    Chunked,
}

pub(super) struct ForwardHeaders<'a> {
    pub(super) headers: Vec<(&'a str, &'a str)>,
    pub(super) framing: BodyFraming,
}

fn is_allowed_request_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "content-type" | "accept" | "session_id" | "anthropic-version" | "anthropic-beta"
    )
}

pub(super) fn parse_forward_headers<'a>(headers: &[&'a str]) -> Result<ForwardHeaders<'a>, ()> {
    let mut forwarded = Vec::new();
    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    for line in headers {
        let Some((name, raw_value)) = line.split_once(':') else {
            return Err(());
        };
        if !is_valid_header_name(name) || !is_valid_header_value(raw_value) {
            return Err(());
        }
        let value = raw_value.trim_matches([' ', '\t']);
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "content-length" => {
                if content_length.is_some()
                    || value.is_empty()
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(());
                }
                let parsed: u64 = value.parse().map_err(|_| ())?;
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                if chunked || !value.eq_ignore_ascii_case("chunked") {
                    return Err(());
                }
                chunked = true;
            }
            other if is_allowed_request_header(other) => {
                forwarded.push((name, value));
            }
            _ => {}
        }
    }
    if chunked && content_length.is_some() {
        return Err(());
    }
    let framing = if chunked {
        BodyFraming::Chunked
    } else if let Some(length) = content_length {
        BodyFraming::ContentLength(length)
    } else {
        BodyFraming::None
    };
    Ok(ForwardHeaders {
        headers: forwarded,
        framing,
    })
}

pub(super) fn should_forward_response_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "transfer-encoding"
            | "content-length"
            | "content-encoding"
            | "connection"
            | "keep-alive"
            | "upgrade"
            | "te"
            | "proxy-authenticate"
            | "proxy-connection"
            | "x-smenos-proxy-error"
    )
}

fn close_gracefully(stream: &mut UnixStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let Some(deadline) = Instant::now().checked_add(CLOSE_DRAIN_TIMEOUT) else {
        let _ = stream.shutdown(Shutdown::Read);
        return;
    };
    let mut drained = 0usize;
    let mut buffer = [0u8; 4096];
    while drained < MAX_HEADER_BYTES {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let limit = buffer.len().min(MAX_HEADER_BYTES - drained);
        match stream.read(&mut buffer[..limit]) {
            Ok(0) => break,
            Ok(count) => drained += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.shutdown(Shutdown::Read);
}

fn write_slices_with_timeout(stream: &mut UnixStream, slices: &[&[u8]], timeout: Duration) -> bool {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    for &slice in slices {
        let mut written = 0usize;
        while written < slice.len() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            if stream.set_write_timeout(Some(remaining)).is_err() {
                return false;
            }
            match stream.write(&slice[written..]) {
                Ok(0) => return false,
                Ok(count) => written += count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }
    stream.flush().is_ok()
}

pub(super) fn send_status_body(stream: &mut UnixStream, status: &str, body: &str) {
    assert!(
        !body.is_empty(),
        "proxy status error body must not be empty"
    );
    let bytes = body.as_bytes();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    if write_slices_with_timeout(stream, &[head.as_bytes(), bytes], ERROR_WRITE_TIMEOUT) {
        close_gracefully(stream);
    } else {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

pub(super) fn send_json_status_body(stream: &mut UnixStream, status: &str, message: &str) {
    let payload = json!({
        "error": {
            "message": message,
            "type": "invalid_request_error",
        }
    })
    .to_string();
    let bytes = payload.as_bytes();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    if write_slices_with_timeout(stream, &[head.as_bytes(), bytes], ERROR_WRITE_TIMEOUT) {
        close_gracefully(stream);
    } else {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

pub(super) fn send_proxy_error(stream: &mut UnixStream, status: &str, kind: &str, body: &str) {
    let effective = if body.trim().is_empty() { status } else { body };
    let bytes = effective.as_bytes();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n{PROXY_ERROR_HEADER}: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = write_slices_with_timeout(stream, &[response.as_bytes(), bytes], ERROR_WRITE_TIMEOUT);
    let _ = stream.shutdown(Shutdown::Both);
}

struct DeadlineReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Option<Instant>,
    shutdown: &'a AtomicBool,
    judge_cancel: Option<(&'a JudgeSlotState, u64)>,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.shutdown.load(Ordering::Relaxed)
                || self
                    .judge_cancel
                    .is_some_and(|(js, id)| !js.is_invocation_active(id))
            {
                return Err(std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "proxy shutting down",
                ));
            }
            if let Some(deadline) = self.deadline {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "request body timed out",
                    ));
                };
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "request body timed out",
                    ));
                };
                let _ = self
                    .stream
                    .set_read_timeout(Some(remaining.min(IN_FLIGHT_POLL_SLICE)));
            } else {
                let _ = self.stream.set_read_timeout(Some(IN_FLIGHT_POLL_SLICE));
            }
            match self.stream.read(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::TimedOut =>
                {
                    if self.shutdown.load(Ordering::Relaxed)
                        || self
                            .judge_cancel
                            .is_some_and(|(js, id)| !js.is_invocation_active(id))
                    {
                        return Err(std::io::Error::new(
                            ErrorKind::ConnectionAborted,
                            "proxy shutting down",
                        ));
                    }
                    if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
                        return Err(std::io::Error::new(
                            ErrorKind::TimedOut,
                            "request body timed out",
                        ));
                    }
                    continue;
                }
                other => return other,
            }
        }
    }
}

pub(super) enum BodyReadError {
    BadRequest,
    TooLarge,
    TrailerTooLarge,
    Timeout,
}

fn read_crlf_line_capped<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut line = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                return Err(BodyReadError::Timeout);
            }
            Err(_) => return Err(BodyReadError::BadRequest),
        };
        if available.is_empty() {
            return Err(BodyReadError::BadRequest);
        }
        let take = match available.iter().position(|byte| *byte == b'\n') {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if line.len() + take > limit {
            return Err(BodyReadError::BadRequest);
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if line.ends_with(b"\n") {
            if !line.ends_with(b"\r\n") || line[..line.len() - 2].contains(&b'\r') {
                return Err(BodyReadError::BadRequest);
            }
            return Ok(line);
        }
    }
}

fn read_exact_bytes<R: Read>(
    reader: &mut R,
    mut remaining: u64,
    dst: &mut Vec<u8>,
) -> Result<(), BodyReadError> {
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let to_read = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        match reader.read(&mut buf[..to_read]) {
            Ok(0) => return Err(BodyReadError::BadRequest),
            Ok(count) => {
                dst.extend_from_slice(&buf[..count]);
                remaining -= count as u64;
            }
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                return Err(BodyReadError::Timeout);
            }
            Err(_) => return Err(BodyReadError::BadRequest),
        }
    }
    Ok(())
}

pub(super) fn read_request_body(
    client: &mut UnixStream,
    leftover: &[u8],
    framing: BodyFraming,
    timeout: Duration,
    shutdown: &AtomicBool,
    judge_cancel: Option<(&JudgeSlotState, u64)>,
) -> Result<Vec<u8>, BodyReadError> {
    let deadline = Instant::now().checked_add(timeout);
    let reader = DeadlineReader {
        stream: client,
        deadline,
        shutdown,
        judge_cancel,
    };
    let mut chained = leftover.chain(reader);
    match framing {
        BodyFraming::None => Ok(Vec::new()),
        BodyFraming::ContentLength(expected) => {
            if expected > MAX_REQUEST_BODY_BYTES {
                return Err(BodyReadError::TooLarge);
            }
            let mut body = Vec::new();
            read_exact_bytes(&mut chained, expected, &mut body)?;
            Ok(body)
        }
        BodyFraming::Chunked => {
            let mut buffered = BufReader::new(chained);
            let mut body = Vec::new();
            let mut total: u64 = 0;
            loop {
                let line = read_crlf_line_capped(&mut buffered, MAX_CHUNK_LINE_BYTES)?;
                let text = std::str::from_utf8(&line).map_err(|_| BodyReadError::BadRequest)?;
                let without_crlf = &text[..text.len() - 2];
                let hex = without_crlf.split(';').next().unwrap_or("");
                if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(BodyReadError::BadRequest);
                }
                let size = u64::from_str_radix(hex, 16).map_err(|_| BodyReadError::BadRequest)?;
                if size == 0 {
                    let mut trailer_bytes: usize = 0;
                    loop {
                        let trailer = read_crlf_line_capped(&mut buffered, MAX_CHUNK_LINE_BYTES)?;
                        if trailer == b"\r\n" {
                            return Ok(body);
                        }
                        trailer_bytes = trailer_bytes
                            .checked_add(trailer.len())
                            .ok_or(BodyReadError::TrailerTooLarge)?;
                        if trailer_bytes > MAX_HEADER_BYTES {
                            return Err(BodyReadError::TrailerTooLarge);
                        }
                    }
                }
                total = total.checked_add(size).ok_or(BodyReadError::TooLarge)?;
                if total > MAX_REQUEST_BODY_BYTES {
                    return Err(BodyReadError::TooLarge);
                }
                read_exact_bytes(&mut buffered, size, &mut body)?;
                let mut crlf = [0u8; 2];
                match buffered.read_exact(&mut crlf) {
                    Ok(()) if crlf == *b"\r\n" => {}
                    Ok(()) => return Err(BodyReadError::BadRequest),
                    Err(error) if error.kind() == ErrorKind::TimedOut => {
                        return Err(BodyReadError::Timeout);
                    }
                    Err(_) => return Err(BodyReadError::BadRequest),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_shared_state(budget_dollars: f64) -> Arc<SharedJudgeState> {
        let Ok(ledger) = SlotUsageLedger::load(None, "judge", false, false, TokenCounts::default())
        else {
            panic!("in-memory ledger");
        };
        let prices = Prices {
            input: 2.0,
            cached_input: 0.2,
            cache_write: None,
            output: 6.0,
        };
        Arc::new(SharedJudgeState::new(
            ledger,
            prices,
            "gpt-5-judge".to_owned(),
            budget_dollars,
        ))
    }

    #[test]
    fn judge_request_body_rejects_model_spoofing_service_tier_and_background() {
        assert!(
            validate_and_normalize_judge_request_body(
                Provider::OpenAiResponses,
                "gpt-5-judge",
                br#"{"model":"gpt-5-judge","input":"ok","service_tier":"auto","background":false}"#
                    .to_vec(),
            )
            .is_ok()
        );
        let Ok(filled) = validate_and_normalize_judge_request_body(
            Provider::OpenAiResponses,
            "gpt-5-judge",
            br#"{"input":"missing model"}"#.to_vec(),
        ) else {
            panic!("missing model should be injected");
        };
        let Ok(filled_json) = serde_json::from_slice::<Value>(&filled) else {
            panic!("parse rewritten body");
        };
        assert_eq!(filled_json["model"], json!("gpt-5-judge"));
        assert!(
            validate_and_normalize_judge_request_body(
                Provider::OpenAiResponses,
                "gpt-5-judge",
                br#"{"model":"gpt-5-pro","input":"spoofed"}"#.to_vec(),
            )
            .is_err()
        );
        assert!(
            validate_and_normalize_judge_request_body(
                Provider::OpenAiResponses,
                "gpt-5-judge",
                br#"{"model":"gpt-5-judge","service_tier":"priority","input":"x"}"#.to_vec(),
            )
            .is_err()
        );
        assert!(
            validate_and_normalize_judge_request_body(
                Provider::OpenAiResponses,
                "gpt-5-judge",
                br#"{"model":"gpt-5-judge","background":true,"input":"x"}"#.to_vec(),
            )
            .is_err()
        );

        let Ok(rewritten) = validate_and_normalize_judge_request_body(
            Provider::OpenRouter,
            "openai/gpt-5",
            br#"{"model":"openai/gpt-5","stream":true,"messages":[]}"#.to_vec(),
        ) else {
            panic!("openrouter stream rewrite");
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&rewritten) else {
            panic!("parse rewritten");
        };
        assert_eq!(parsed["stream_options"]["include_usage"], Value::Bool(true));
    }

    #[test]
    fn invocation_isolation_missing_usage_fallback_and_extend_budget_unlatch() {
        let shared = test_shared_state(1.0);
        let slot = JudgeSlotState::new(Arc::clone(&shared));

        let inv1 = slot.begin_invocation();
        let req1 = slot.begin_upstream_request(inv1, 300);
        let _ = slot.on_response_chunk(inv1, req1, 600, None);

        let inv2 = slot.begin_invocation();
        assert_eq!(slot.invocation_tokens(inv2), TokenCounts::default());

        let _ = slot.finalize_upstream_request(FinalizeJudgeRequest {
            invocation_id: inv1,
            req_id: req1,
            is_2xx: true,
            saw_usage: false,
            final_delta: None,
            provider: Provider::OpenAiResponses,
            status_code: 200,
            error_bytes: None,
        });
        assert_eq!(
            slot.invocation_tokens(inv1),
            TokenCounts {
                input_tokens: 100,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 200,
            }
        );
        assert!(slot.take_invocation_metering_error(inv1).is_some());
        assert_eq!(slot.invocation_tokens(inv2), TokenCounts::default());
        assert!(slot.take_invocation_metering_error(inv2).is_none());

        assert!(
            shared
                .record_tokens(
                    TokenCounts {
                        input_tokens: 600_000,
                        cached_input_tokens: 0,
                        cache_write_input_tokens: 0,
                        output_tokens: 0,
                    },
                    600_000,
                )
                .is_ok()
        );
        assert!(shared.is_budget_exceeded());
        shared.set_budget_dollars(5.0);
        assert!(!shared.is_budget_exceeded());

        for _ in 0..80 {
            let _ = slot.begin_invocation();
        }
        let map_len = match slot.invocations.lock() {
            Ok(guard) => guard.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        };
        assert!(map_len <= MAX_RETAINED_JUDGE_INVOCATIONS);
    }

    #[test]
    fn validate_judge_body_does_not_reflect_untrusted_model_value() {
        let spoofed = "\u{80}".repeat(200_000);
        let body = json!({"model": spoofed, "input": "x"}).to_string();
        let Err(err) = validate_and_normalize_judge_request_body(
            Provider::OpenAiResponses,
            "gpt-5-judge",
            body.into_bytes(),
        ) else {
            panic!("expected spoofed model rejection");
        };
        assert!(
            err.len() < 256,
            "error reflected untrusted model value ({} bytes)",
            err.len()
        );
        assert!(err.contains("gpt-5-judge"), "{err}");
        assert!(!err.contains("\\u{80}"), "{err}");
    }

    #[test]
    fn error_writers_time_out_on_stalled_peer_without_blocking() {
        let payload = "x".repeat(512 * 1024);
        for kind in 0..3u8 {
            let Ok((mut writer, _stalled_peer)) = UnixStream::pair() else {
                panic!("unix stream pair");
            };
            let body = payload.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                match kind {
                    0 => send_status_body(&mut writer, "400 Bad Request", &body),
                    1 => send_json_status_body(&mut writer, "400 Bad Request", &body),
                    _ => send_proxy_error(&mut writer, "503 Service Unavailable", "retry", &body),
                }
                let _ = tx.send(());
            });
            assert!(
                rx.recv_timeout(Duration::from_secs(3)).is_ok(),
                "error writer {kind} hung indefinitely on stalled non-reading peer"
            );
        }
    }

    #[test]
    fn chunked_trailers_are_bounded_by_max_header_bytes() {
        let Ok((mut ok_client, mut ok_server)) = UnixStream::pair() else {
            panic!("unix stream pair");
        };
        let ok_raw = b"2\r\n{}\r\n0\r\nX-Checksum: ok\r\n\r\n";
        let ok_writer = std::thread::spawn(move || {
            let _ = ok_client.write_all(ok_raw);
        });
        let shutdown = AtomicBool::new(false);
        let ok_res = read_request_body(
            &mut ok_server,
            &[],
            BodyFraming::Chunked,
            Duration::from_secs(5),
            &shutdown,
            None,
        );
        drop(ok_server);
        let _ = ok_writer.join();
        assert!(matches!(ok_res, Ok(ref bytes) if bytes == b"{}"));

        let Ok((mut client, mut server)) = UnixStream::pair() else {
            panic!("unix stream pair");
        };
        let mut raw = Vec::from(&b"2\r\n{}\r\n0\r\n"[..]);
        for _ in 0..32 {
            raw.extend_from_slice(b"X-Trailer: ");
            raw.extend_from_slice(&[b'a'; 900]);
            raw.extend_from_slice(b"\r\n");
        }
        let writer = std::thread::spawn(move || {
            let _ = client.write_all(&raw);
        });
        let result = read_request_body(
            &mut server,
            &[],
            BodyFraming::Chunked,
            Duration::from_secs(5),
            &shutdown,
            None,
        );
        drop(server);
        let _ = writer.join();
        assert!(
            matches!(result, Err(BodyReadError::TrailerTooLarge)),
            "oversized chunked trailers must fail with TrailerTooLarge"
        );
    }

    #[test]
    fn judge_slot_surfaces_ledger_persistence_failure_in_metering_and_spent_dollars() {
        struct TempDir(std::path::PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = crate::fs_safe::remove_dir_all_safe(&self.0);
            }
        }
        let root =
            std::env::temp_dir().join(format!("smenos-judge-persist-test-{}", std::process::id()));
        let _ = crate::fs_safe::remove_dir_all_safe(&root);
        let _cleanup = TempDir(root.clone());
        let usage_dir = root.join("proxy-usage");
        let Ok(ledger) = SlotUsageLedger::load(
            Some(&usage_dir),
            "judge",
            true,
            false,
            TokenCounts::default(),
        ) else {
            panic!("load judge ledger");
        };
        let prices = Prices {
            input: 2.0,
            cached_input: 0.2,
            cache_write: None,
            output: 6.0,
        };
        let shared = Arc::new(SharedJudgeState::new(
            ledger,
            prices,
            "gpt-5-judge".to_owned(),
            1.0,
        ));
        let slot = JudgeSlotState::new(Arc::clone(&shared));
        let inv = slot.begin_invocation();
        let req = slot.begin_upstream_request(inv, 100);
        if let Err(err) = crate::fs_safe::remove_dir_all_safe(&usage_dir) {
            panic!("remove usage dir: {err}");
        }
        let delta = TokenCounts {
            input_tokens: 600_000,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 500,
        };
        assert!(
            slot.on_response_chunk(inv, req, 128, Some((delta, 600_500)))
                .is_err()
        );
        assert!(shared.ensure_persisted().is_err());
        assert!(
            !shared.is_budget_exceeded(),
            "is_budget_exceeded must stay false while persist_error is latched so supervisor reaches spent_dollars()"
        );
        let Err(spent_err) = shared.spent_dollars() else {
            panic!("spent_dollars must return persistence error");
        };
        let root_str = root.display().to_string();
        let usage_str = usage_dir.display().to_string();
        assert!(spent_err.contains(&usage_str), "{spent_err}");
        let Some(err) = slot.take_invocation_metering_error(inv) else {
            panic!("expected metering error after persistence failure");
        };
        assert_eq!(err, "failed to persist authoritative judge usage ledger");
        assert!(
            !err.contains(&root_str) && !err.contains(&usage_str),
            "{err}"
        );

        if let Err(err) = crate::fs_safe::ensure_dir_exists(&usage_dir) {
            panic!("recreate usage dir: {err}");
        }
        assert!(shared.ensure_persisted().is_ok());
        assert!(shared.is_budget_exceeded());
        let Ok(recovered_spent) = shared.spent_dollars() else {
            panic!("spent_dollars should recover after persistence succeeds");
        };
        assert!(recovered_spent >= 1.2, "{recovered_spent}");
    }

    #[test]
    fn acquire_in_flight_unblocks_immediately_when_invocation_ends_or_rolls_over() {
        let shared = test_shared_state(1.0);
        let slot = Arc::new(JudgeSlotState::new(shared));
        let shutdown = Arc::new(AtomicBool::new(false));
        let inv1 = slot.begin_invocation();
        let Ok(_held) = slot.acquire_in_flight(inv1, Duration::from_secs(5), &shutdown) else {
            panic!("acquire initial in-flight lock");
        };
        let slot_bg = Arc::clone(&slot);
        let shutdown_bg = Arc::clone(&shutdown);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = slot_bg.acquire_in_flight(inv1, Duration::from_secs(30), &shutdown_bg);
            let _ = tx.send(matches!(res, Err(InFlightAcquireError::InvocationEnded)));
        });
        assert!(slot.end_invocation(inv1));
        assert!(
            rx.recv_timeout(Duration::from_secs(2))
                .is_ok_and(|ended| ended),
            "queued waiter must wake immediately with InvocationEnded when invocation ends"
        );

        let inv2 = slot.begin_invocation();
        let slot_bg2 = Arc::clone(&slot);
        let shutdown_bg2 = Arc::clone(&shutdown);
        let (tx2, rx2) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = slot_bg2.acquire_in_flight(inv2, Duration::from_secs(30), &shutdown_bg2);
            let _ = tx2.send(matches!(res, Err(InFlightAcquireError::InvocationEnded)));
        });
        let _inv3 = slot.begin_invocation();
        assert!(
            rx2.recv_timeout(Duration::from_secs(2))
                .is_ok_and(|ended| ended),
            "queued waiter must wake immediately with InvocationEnded on slot rollover"
        );
    }
}
