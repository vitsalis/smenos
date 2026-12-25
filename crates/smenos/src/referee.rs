use crate::config::{
    DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS, Direction, Objective, Provider, duration_fits_instant,
};
use crate::fs_safe::open_regular_nofollow;
use crate::results::{self, Judged, Score, Verdict};
use crate::spend::TokenCounts;
use agent::TraceTurn;
use agent::auth::{AuthError, resolve_token};
use agent::model::{Failure, Request, Target, call_request, reply_text};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SECONDS_PER_MINUTE: u64 = 60;
const PROBLEM_SUMMARY_CHARS: usize = 1500;
const MAX_SAMPLED_EARLIER_MILESTONES: usize = 8;
const MAX_RECENT_EVALUATIONS: usize = 8;
const MAX_SAMPLED_EARLIER_STEPS: usize = 12;
const MAX_RECENT_STEPS: usize = 18;
const THOUGHT_SNIPPET_CHARS: usize = 240;
const COMMAND_SNIPPET_CHARS: usize = 240;
const OUTPUT_SNIPPET_CHARS: usize = 240;
const NOTES_SNIPPET_CHARS: usize = 200;

#[derive(Clone)]
pub struct ModelEndpoint {
    pub provider: Provider,
    pub model: String,
    pub reasoning_effort: String,
    pub api_base: String,
    pub auth_file: PathBuf,
    pub max_output_tokens: Option<u64>,
    pub timeout: Duration,
}

#[derive(Debug)]
pub enum RefereeError {
    UsageLimit(String),
    Transient {
        detail: String,
        usage: Option<TokenCounts>,
    },
    Fatal {
        detail: String,
        usage: Option<TokenCounts>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefereeDecision {
    Continue,
    Reset,
}

impl RefereeDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            RefereeDecision::Continue => "CONTINUE",
            RefereeDecision::Reset => "RESET",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RefereeVerdict {
    pub decision: RefereeDecision,
    pub plateau_score: u8,
    pub diagnosis: String,
    pub usage: TokenCounts,
}

fn match_currency_suffix(bytes: &[u8], start: usize) -> Option<usize> {
    let mut k = start;
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        k += 1;
    }
    for word in ["dollars", "dollar", "usd"] {
        let end = k + word.len();
        if end <= bytes.len()
            && bytes[k..end].eq_ignore_ascii_case(word.as_bytes())
            && !bytes
                .get(end)
                .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'$')
        {
            return Some(end);
        }
    }
    None
}

fn has_following_budget_word(bytes: &[u8], start: usize) -> bool {
    let mut k = start;
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
        k += 1;
    }
    if k == start {
        return bytes.get(start) == Some(&b'/');
    }
    for word in [
        "left",
        "remaining",
        "budget",
        "spent",
        "cost",
        "cap",
        "limit",
    ] {
        let end = k + word.len();
        if end <= bytes.len()
            && bytes[k..end].eq_ignore_ascii_case(word.as_bytes())
            && !bytes
                .get(end)
                .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_')
        {
            return true;
        }
    }
    false
}

fn looks_like_inline_latex_math(bytes: &[u8], dollar_start: usize, after_digits: usize) -> bool {
    let mut k = after_digits;
    let mut saw_math_op = false;
    while k < bytes.len() {
        let ch = bytes[k];
        if ch == b'\n' || ch == b'\r' {
            return false;
        }
        if matches!(ch, b'+' | b'=' | b'^' | b'<' | b'>' | b'\\') {
            saw_math_op = true;
        }
        if ch == b'$' {
            let next = bytes.get(k + 1).copied();
            if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'$') {
                return false;
            }
            return k == after_digits || (saw_math_op && k - dollar_start <= 64);
        }
        k += 1;
    }
    false
}

fn match_usd_span(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'$' || i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_digit() {
        return None;
    }
    if i > 0
        && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'\\' | b'$'))
    {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    let int_digits = j - (i + 1);
    let mut has_thousands = false;
    if int_digits <= 3 {
        while j + 4 <= bytes.len()
            && bytes[j] == b','
            && bytes[j + 1..j + 4].iter().all(u8::is_ascii_digit)
            && !bytes.get(j + 4).is_some_and(u8::is_ascii_digit)
        {
            has_thousands = true;
            j += 4;
        }
    }
    let mut has_decimal = false;
    if j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
        has_decimal = true;
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
    }
    if bytes
        .get(j)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'$')
    {
        return None;
    }
    if let Some(suffix_end) = match_currency_suffix(bytes, j) {
        return Some(suffix_end);
    }
    if has_decimal || has_thousands {
        return Some(j);
    }
    if bytes
        .get(j)
        .is_some_and(|&ch| matches!(ch, b'+' | b'^' | b'='))
        || looks_like_inline_latex_math(bytes, i, j)
    {
        return None;
    }
    if int_digits >= 2 || has_following_budget_word(bytes, j) {
        return Some(j);
    }
    None
}

pub fn redact_usd(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = match_usd_span(bytes, i) {
            out.push_str("[redacted]");
            i = end;
        } else {
            let Some(ch) = input[i..].chars().next() else {
                unreachable!("byte index {i} is on a valid UTF-8 char boundary");
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn clean_snippet(text: &str, max_chars: usize) -> String {
    let redacted = redact_usd(text);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let truncated: String = collapsed.chars().take(max_chars).collect();
    format!("{truncated}...")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let redacted = redact_usd(text).trim().to_owned();
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    let truncated: String = redacted.chars().take(max_chars).collect();
    format!("{truncated}...")
}

fn even_sample<T: Clone>(items: &[T], max_count: usize) -> Vec<T> {
    assert!(max_count > 0, "sample size must be positive");
    if items.len() <= max_count {
        return items.to_vec();
    }
    if max_count == 1 {
        return vec![items[items.len() - 1].clone()];
    }
    let last = items.len() - 1;
    (0..max_count)
        .map(|slot| {
            let idx = (slot * last) / (max_count - 1);
            items[idx].clone()
        })
        .collect()
}

#[derive(Clone)]
struct DigestStep {
    at: u64,
    thought: String,
    command: String,
    output: String,
}

fn collect_input_tool_outputs(items: &[Value]) -> Vec<(String, String)> {
    let mut outputs = Vec::new();
    for item in items {
        if item["type"] == "function_call_output" {
            if let (Some(call_id), Some(output)) =
                (item["call_id"].as_str(), item["output"].as_str())
            {
                outputs.push((call_id.to_owned(), output.to_owned()));
            }
            continue;
        }
        if item["role"] == "tool" {
            if let (Some(call_id), Some(output)) =
                (item["tool_call_id"].as_str(), item["content"].as_str())
            {
                outputs.push((call_id.to_owned(), output.to_owned()));
            }
            continue;
        }
        if item["role"] == "user"
            && let Some(blocks) = item["content"].as_array()
        {
            for block in blocks {
                if block["type"] == "tool_result"
                    && let Some(call_id) = block["tool_use_id"].as_str()
                {
                    let text = if let Some(s) = block["content"].as_str() {
                        s.to_owned()
                    } else if let Some(arr) = block["content"].as_array() {
                        arr.iter()
                            .filter_map(|part| part["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    };
                    outputs.push((call_id.to_owned(), text));
                }
            }
        }
    }
    outputs
}

fn parse_bash_command_from_args(raw: &Value) -> String {
    if let Some(obj) = raw.as_object() {
        return obj
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
    }
    if let Some(json_str) = raw.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(json_str)
    {
        return parsed
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or(json_str)
            .to_owned();
    }
    String::new()
}

fn extract_entry_thoughts_and_calls(output_items: &[Value]) -> (String, Vec<(String, String)>) {
    let mut thoughts = Vec::new();
    let mut calls = Vec::new();
    for item in output_items {
        match item["type"].as_str() {
            Some("reasoning") => {
                if let Some(summary) = item["summary"].as_array() {
                    for part in summary {
                        if let Some(text) = part["text"].as_str()
                            && !text.trim().is_empty()
                        {
                            thoughts.push(text.to_owned());
                        }
                    }
                } else if let Some(text) = item["text"].as_str()
                    && !text.trim().is_empty()
                {
                    thoughts.push(text.to_owned());
                }
            }
            Some("message") => {
                if let Some(content) = item["content"].as_array() {
                    for part in content {
                        if let Some(text) = part["text"].as_str()
                            && !text.trim().is_empty()
                        {
                            thoughts.push(text.to_owned());
                        }
                    }
                }
            }
            Some("function_call") => {
                let call_id = item["call_id"].as_str().unwrap_or_default().to_owned();
                let name = item["name"].as_str().unwrap_or("bash");
                let cmd = if name == "bash" {
                    parse_bash_command_from_args(&item["arguments"])
                } else {
                    format!("{name} {}", item["arguments"])
                };
                calls.push((call_id, cmd));
            }
            _ => {}
        }

        if item["role"] == "assistant" {
            if let Some(blocks) = item["content"].as_array() {
                for block in blocks {
                    match block["type"].as_str() {
                        Some("thinking") => {
                            if let Some(text) = block["thinking"].as_str()
                                && !text.trim().is_empty()
                            {
                                thoughts.push(text.to_owned());
                            }
                        }
                        Some("text") => {
                            if let Some(text) = block["text"].as_str()
                                && !text.trim().is_empty()
                            {
                                thoughts.push(text.to_owned());
                            }
                        }
                        Some("tool_use") => {
                            let call_id = block["id"].as_str().unwrap_or_default().to_owned();
                            let name = block["name"].as_str().unwrap_or("bash");
                            let cmd = if name == "bash" {
                                parse_bash_command_from_args(&block["input"])
                            } else {
                                format!("{name} {}", block["input"])
                            };
                            calls.push((call_id, cmd));
                        }
                        _ => {}
                    }
                }
            } else {
                for key in ["reasoning", "reasoning_content"] {
                    if let Some(text) = item[key].as_str()
                        && !text.trim().is_empty()
                    {
                        thoughts.push(text.to_owned());
                    }
                }
                if let Some(details) = item["reasoning_details"].as_array() {
                    for detail in details {
                        if let Some(text) = detail["text"]
                            .as_str()
                            .or_else(|| detail["summary"].as_str())
                            && !text.trim().is_empty()
                        {
                            thoughts.push(text.to_owned());
                        }
                    }
                }
                if let Some(text) = item["content"].as_str()
                    && !text.trim().is_empty()
                {
                    thoughts.push(text.to_owned());
                }
                if let Some(tool_calls) = item["tool_calls"].as_array() {
                    for call in tool_calls {
                        let call_id = call["id"].as_str().unwrap_or_default().to_owned();
                        let name = call["function"]["name"].as_str().unwrap_or("bash");
                        let cmd = if name == "bash" {
                            parse_bash_command_from_args(&call["function"]["arguments"])
                        } else {
                            format!("{name} {}", call["function"]["arguments"])
                        };
                        calls.push((call_id, cmd));
                    }
                }
            }
        }
    }
    (thoughts.join(" "), calls)
}

fn trace_entries_to_steps(entries: &[TraceTurn], agent_is_running: bool) -> Vec<DigestStep> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut steps: Vec<DigestStep> = Vec::new();
    let mut step_calls: Vec<(String, usize, bool, bool)> = Vec::new();
    let total_entries = entries.len();

    for (entry_idx, entry) in entries.iter().enumerate() {
        let outputs = collect_input_tool_outputs(&entry.input);
        if !outputs.is_empty() && !step_calls.is_empty() {
            let unanswered_count = step_calls.iter().filter(|(_, _, ans, _)| !*ans).count();
            if entry.afresh && outputs.len() > unanswered_count {
                let mut replay_consumed = vec![false; step_calls.len()];
                for (call_id, out_text) in outputs {
                    if let Some((slot_idx, (_, step_idx, answered, _))) = step_calls
                        .iter_mut()
                        .enumerate()
                        .find(|(idx, (id, _, _, _))| !replay_consumed[*idx] && id == &call_id)
                    {
                        replay_consumed[slot_idx] = true;
                        *answered = true;
                        steps[*step_idx].output = out_text;
                    }
                }
            } else {
                for (call_id, out_text) in outputs {
                    if let Some((_, step_idx, answered, _)) = step_calls
                        .iter_mut()
                        .find(|(id, _, ans, _)| !*ans && id == &call_id)
                    {
                        *answered = true;
                        steps[*step_idx].output = out_text;
                    }
                }
            }
        }

        let at = entry.at;
        let (thought, calls) = extract_entry_thoughts_and_calls(&entry.output);
        if calls.is_empty() {
            if !thought.trim().is_empty() {
                steps.push(DigestStep {
                    at,
                    thought,
                    command: "[reply without tool call]".to_owned(),
                    output: String::new(),
                });
            }
            continue;
        }
        let is_last_entry = entry_idx + 1 == total_entries;
        for (call_idx, (call_id, command)) in calls.into_iter().enumerate() {
            let step_thought = if call_idx == 0 {
                thought.clone()
            } else {
                String::new()
            };
            let step_idx = steps.len();
            steps.push(DigestStep {
                at,
                thought: step_thought,
                command,
                output: String::new(),
            });
            step_calls.push((call_id, step_idx, false, is_last_entry));
        }
    }

    for (_, step_idx, answered, is_last_entry) in step_calls {
        if !answered {
            steps[step_idx].output = if is_last_entry && agent_is_running {
                "[currently running]".to_owned()
            } else {
                "[no output traced]".to_owned()
            };
        }
    }
    steps
}

const LEG_TRACE_READ_BYTES_MAX: u64 = 64 * 1024 * 1024;
const TRACE_LINE_BYTES_MAX: usize = 4 * 1024 * 1024;

fn read_leg_trace_steps(
    trace_path: &Path,
    leg_trace_start_offset: u64,
    agent_is_running: bool,
) -> Vec<DigestStep> {
    let Ok(mut file) = open_regular_nofollow(trace_path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();
    if file_len <= leg_trace_start_offset {
        return Vec::new();
    }
    let available = file_len - leg_trace_start_offset;
    let start = if available > LEG_TRACE_READ_BYTES_MAX {
        file_len - LEG_TRACE_READ_BYTES_MAX
    } else {
        leg_trace_start_offset
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut reader = std::io::BufReader::new(file.take(file_len - start));
    let mut skip_until_newline = start > leg_trace_start_offset;
    let mut line_buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut entries: Vec<TraceTurn> = Vec::new();
    loop {
        let consumed = {
            let Ok(chunk) = std::io::BufRead::fill_buf(&mut reader) else {
                break;
            };
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                if !skip_until_newline
                    && !oversized
                    && line_buf.len().saturating_add(pos) <= TRACE_LINE_BYTES_MAX
                {
                    let slice = if line_buf.is_empty() {
                        &chunk[..pos]
                    } else {
                        line_buf.extend_from_slice(&chunk[..pos]);
                        line_buf.as_slice()
                    };
                    if !slice.is_empty()
                        && let Ok(turn) = serde_json::from_slice::<TraceTurn>(slice)
                    {
                        entries.push(turn);
                    }
                }
                line_buf.clear();
                oversized = false;
                skip_until_newline = false;
                pos + 1
            } else {
                let chunk_len = chunk.len();
                if !skip_until_newline && !oversized {
                    if line_buf.len().saturating_add(chunk_len) <= TRACE_LINE_BYTES_MAX {
                        line_buf.extend_from_slice(chunk);
                    } else {
                        line_buf.clear();
                        oversized = true;
                    }
                }
                chunk_len
            }
        };
        std::io::BufRead::consume(&mut reader, consumed);
    }
    trace_entries_to_steps(&entries, agent_is_running)
}

fn is_submit_command(command: &str) -> bool {
    command
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|token| token == "submit")
}

fn has_nonzero_exit(output: &str) -> bool {
    let Some(last) = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    if last.starts_with("[killed after ") || last.starts_with("[signal ") {
        return true;
    }
    if let Some(rest) = last.strip_prefix("[exit ")
        && let Some((code_str, _)) = rest.split_once(',')
        && let Ok(code) = code_str.trim().parse::<i32>()
    {
        return code != 0;
    }
    false
}

fn select_earlier_step_indices(earlier: &[DigestStep], max_count: usize) -> Vec<usize> {
    assert!(max_count > 0, "sample size must be positive");
    let mut priority = Vec::new();
    let mut other = Vec::new();
    for (idx, step) in earlier.iter().enumerate() {
        if is_submit_command(&step.command) || has_nonzero_exit(&step.output) {
            priority.push(idx);
        } else {
            other.push(idx);
        }
    }
    if priority.len() >= max_count {
        return even_sample(&priority, max_count);
    }
    let remaining = max_count - priority.len();
    if !other.is_empty() {
        priority.extend(even_sample(&other, remaining));
        priority.sort_unstable();
    }
    priority
}

fn compute_milestones(
    all_results: &[Judged],
    agent: u32,
    current_leg: u64,
    isolated: bool,
    objective: &Objective,
) -> HashMap<u64, &'static str> {
    let relevant = all_results.iter().filter(|r| {
        !isolated
            || r.agent().is_none()
            || (r.agent() == Some(agent) && r.leg() == Some(current_leg))
    });
    results::historical_milestones(relevant, objective)
}

fn format_eval_line(result: &Judged, base_at: u64, milestone: Option<&str>) -> String {
    let mins = result.at.saturating_sub(base_at) / SECONDS_PER_MINUTE;
    let leg_num = result.leg_number().unwrap_or(result.number);
    let tag = milestone.map_or(String::new(), |m| format!(" {m}"));
    let detail = match &result.verdict {
        Verdict::Valid { score, notes } => {
            let score_str = match score {
                Score::Measure { measure } => format!("measure={measure}"),
                Score::Metrics { metrics } => results::format_metrics(metrics),
                Score::Finding { dedup_key, tags } => {
                    if tags.is_empty() {
                        format!("dedup_key={dedup_key}")
                    } else {
                        format!("dedup_key={dedup_key} {}", results::format_tags(tags))
                    }
                }
            };
            format!(
                "valid ({score_str}){tag} notes=\"{}\"",
                clean_snippet(notes, NOTES_SNIPPET_CHARS)
            )
        }
        Verdict::Withdrawn { score, notes, .. } => {
            let score_str = match score {
                Score::Measure { measure } => format!("measure={measure}"),
                Score::Metrics { metrics } => results::format_metrics(metrics),
                Score::Finding { dedup_key, tags } => {
                    if tags.is_empty() {
                        format!("dedup_key={dedup_key}")
                    } else {
                        format!("dedup_key={dedup_key} {}", results::format_tags(tags))
                    }
                }
            };
            format!(
                "withdrawn ({score_str}){tag} notes=\"{}\"",
                clean_snippet(notes, NOTES_SNIPPET_CHARS)
            )
        }
        Verdict::Invalid {
            failure_reason,
            notes,
        } => format!(
            "invalid ({}) notes=\"{}\"",
            failure_reason.as_str(),
            clean_snippet(notes, NOTES_SNIPPET_CHARS)
        ),
        Verdict::Retracted { notes, .. } => {
            format!(
                "retracted notes=\"{}\"",
                clean_snippet(notes, NOTES_SNIPPET_CHARS)
            )
        }
    };
    format!("- @{mins}m submission #{leg_num}: {detail}")
}

fn format_step_line(index: usize, step: &DigestStep, base_at: u64) -> String {
    let mins = step.at.saturating_sub(base_at) / SECONDS_PER_MINUTE;
    let thought = clean_snippet(&step.thought, THOUGHT_SNIPPET_CHARS);
    let command = clean_snippet(&step.command, COMMAND_SNIPPET_CHARS);
    let output = clean_snippet(&step.output, OUTPUT_SNIPPET_CHARS);
    let mut line = format!("- step {} @{mins}m:", index + 1);
    if !thought.is_empty() {
        line.push_str(&format!(" thought=\"{thought}\""));
    }
    line.push_str(&format!(" cmd=`{command}`"));
    if !output.is_empty() {
        line.push_str(&format!(" out=\"{output}\""));
    }
    line
}

pub struct LegDigestInput<'a> {
    pub trace_path: &'a Path,
    pub leg_trace_start_offset: u64,
    pub leg_start_at: u64,
    pub agent_is_running: bool,
    pub agent: u32,
    pub current_leg: u64,
    pub isolated: bool,
    pub objective: &'a Objective,
    pub all_results: &'a [Judged],
}

pub fn build_leg_digest(input: LegDigestInput<'_>) -> String {
    let LegDigestInput {
        trace_path,
        leg_trace_start_offset,
        leg_start_at,
        agent_is_running,
        agent,
        current_leg,
        isolated,
        objective,
        all_results,
    } = input;
    let steps = read_leg_trace_steps(trace_path, leg_trace_start_offset, agent_is_running);
    let mut leg_evals: Vec<&Judged> = all_results
        .iter()
        .filter(|r| r.agent() == Some(agent) && r.leg() == Some(current_leg))
        .collect();
    leg_evals.sort_by_key(|r| r.number);

    let base_at = steps
        .first()
        .map(|s| s.at)
        .into_iter()
        .chain(leg_evals.first().map(|r| r.at))
        .chain(std::iter::once(leg_start_at))
        .min()
        .unwrap_or(leg_start_at);

    let milestones = compute_milestones(all_results, agent, current_leg, isolated, objective);

    let mut sections = Vec::new();
    sections.push(format!(
        "Leg summary: total_steps={}, settled_submissions={}",
        steps.len(),
        leg_evals.len()
    ));

    if leg_evals.is_empty() {
        sections.push("Evaluations in this leg:\n- none settled yet".to_owned());
    } else {
        let recent_eval_start = leg_evals.len().saturating_sub(MAX_RECENT_EVALUATIONS);
        let earlier_evals = &leg_evals[..recent_eval_start];
        let recent_evals = &leg_evals[recent_eval_start..];
        let earlier_milestones: Vec<&Judged> = earlier_evals
            .iter()
            .copied()
            .filter(|r| milestones.contains_key(&r.number))
            .collect();
        let sampled_milestones = even_sample(&earlier_milestones, MAX_SAMPLED_EARLIER_MILESTONES);

        let mut eval_lines = Vec::new();
        for r in sampled_milestones {
            eval_lines.push(format_eval_line(
                r,
                base_at,
                milestones.get(&r.number).copied(),
            ));
        }
        for r in recent_evals {
            eval_lines.push(format_eval_line(
                r,
                base_at,
                milestones.get(&r.number).copied(),
            ));
        }
        sections.push(format!(
            "Evaluations in this leg:\n{}",
            eval_lines.join("\n")
        ));
    }

    if steps.is_empty() {
        sections.push("Steps in this leg:\n- none traced yet".to_owned());
    } else {
        let recent_step_start = steps.len().saturating_sub(MAX_RECENT_STEPS);
        let earlier = &steps[..recent_step_start];
        if !earlier.is_empty() {
            let sampled_indices = select_earlier_step_indices(earlier, MAX_SAMPLED_EARLIER_STEPS);
            let lines: Vec<String> = sampled_indices
                .into_iter()
                .map(|idx| format_step_line(idx, &earlier[idx], base_at))
                .collect();
            sections.push(format!("Earlier steps:\n{}", lines.join("\n")));
        }
        let recent_lines: Vec<String> = steps[recent_step_start..]
            .iter()
            .enumerate()
            .map(|(offset, step)| format_step_line(recent_step_start + offset, step, base_at))
            .collect();
        sections.push(format!("Recent steps:\n{}", recent_lines.join("\n")));
    }

    sections.join("\n\n")
}

fn referee_system_prompt(objective: &Objective) -> String {
    let gate2 = match objective {
        Objective::SingleDirection { direction, .. } => {
            let dir_word = match direction {
                Direction::Higher => "higher",
                Direction::Lower => "lower",
            };
            format!(
                "Objective: single-direction optimization ({dir_word} measure is better).\n\
                 Gate 2 (Locked in a Local Idea Basin / Diminishing-Returns Grind): The agent is micro-tuning constants, sweeping hyperparameters, micro-optimizing the same algorithmic structure with flat or tiny gains, or repeatedly failing to patch the same broken approach instead of testing a structurally distinct idea."
            )
        }
        Objective::ParetoFrontier { metrics, .. } => {
            let spec: Vec<String> = metrics
                .iter()
                .map(|(k, d)| {
                    let dw = match d {
                        Direction::Higher => "higher",
                        Direction::Lower => "lower",
                    };
                    format!("{k}:{dw}")
                })
                .collect();
            format!(
                "Objective: pareto-frontier multi-metric optimization ({}).\n\
                 Gate 2 (Locked in a Local Idea Basin / Diminishing-Returns Grind): The agent is perturbing parameters along one already-explored tradeoff curve (producing dominated or epsilon-covered variants) or repeating minor tweaks to one design rather than exploring a distinct tradeoff or construction.",
                spec.join(", ")
            )
        }
        Objective::Catalog => {
            "Objective: catalog finding discovery (distinct valid findings keyed by dedup_key).\n\
             Gate 2 (Locked in a Local Idea Basin / Diminishing-Returns Grind): The agent is re-auditing the same code path or invariant, submitting duplicate dedup_keys or minor variants of already-rejected speculative findings, or circling without opening a new attack surface."
                .to_owned()
        }
    };

    format!(
        "You are the Two-Gate Relay Referee for an autonomous research agent leg.\n\
         Decide whether the current leg should CONTINUE or RESET to a clean workspace.\n\n\
         Gate 1 (Past Initial Setup & Probe): The agent has completed initial problem and code inspection and has tested at least one concrete hypothesis or candidate. If the agent is still in genuine initial setup, exploration, or running its first working probe, Gate 1 is NOT met: output decision \"CONTINUE\" with plateau_score below 50.\n\n\
         {gate2}\n\n\
         Output RESET only when BOTH Gate 1 AND Gate 2 are clearly met.\n\
         Respond with a single strict JSON object and nothing else:\n\
         {{\"decision\": \"CONTINUE\" or \"RESET\", \"plateau_score\": <integer 0..100>, \"diagnosis\": \"<concise 1-2 sentence behavioral diagnosis>\"}}"
    )
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = match rest.find('\n') {
            Some(nl) => &rest[nl + 1..],
            None => rest,
        };
        if let Some(end) = after_lang.rfind("```") {
            return after_lang[..end].trim();
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && start <= end
    {
        return &trimmed[start..=end];
    }
    trimmed
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRefereeVerdict {
    decision: String,
    plateau_score: u64,
    diagnosis: String,
}

pub fn parse_referee_verdict(
    raw: &str,
    usage: TokenCounts,
) -> Result<RefereeVerdict, RefereeError> {
    let json_slice = strip_code_fences(raw);
    let parsed: RawRefereeVerdict =
        serde_json::from_str(json_slice).map_err(|error| RefereeError::Transient {
            detail: format!("invalid referee verdict JSON: {error}"),
            usage: Some(usage),
        })?;
    let decision = match parsed.decision.trim() {
        "CONTINUE" => RefereeDecision::Continue,
        "RESET" => RefereeDecision::Reset,
        other => {
            return Err(RefereeError::Transient {
                detail: format!("invalid referee decision {other:?}; expected CONTINUE or RESET"),
                usage: Some(usage),
            });
        }
    };
    if parsed.plateau_score > 100 {
        return Err(RefereeError::Transient {
            detail: format!(
                "invalid referee plateau_score {}; expected 0..=100",
                parsed.plateau_score
            ),
            usage: Some(usage),
        });
    }
    Ok(RefereeVerdict {
        decision,
        plateau_score: parsed.plateau_score as u8,
        diagnosis: parsed.diagnosis.trim().to_owned(),
        usage,
    })
}

pub fn evaluate_referee(
    endpoint: &ModelEndpoint,
    problem: &str,
    objective: &Objective,
    digest: &str,
) -> Result<RefereeVerdict, RefereeError> {
    let system_prompt = referee_system_prompt(objective);
    let summary = truncate_chars(problem, PROBLEM_SUMMARY_CHARS);
    let user_prompt = format!("Problem summary:\n{summary}\n\nCurrent leg digest:\n{digest}");
    let (text, usage) = call_model(endpoint, &system_prompt, &user_prompt)?;
    parse_referee_verdict(&text, usage)
}

static HTTP_AGENTS: OnceLock<Mutex<HashMap<Option<Duration>, ureq::Agent>>> = OnceLock::new();

fn build_http_agent(global_timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(global_timeout)
            .build(),
    )
}

fn cached_http_agent(global_timeout: Option<Duration>) -> ureq::Agent {
    let pool = HTTP_AGENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = match pool.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard
        .entry(global_timeout)
        .or_insert_with(|| build_http_agent(global_timeout))
        .clone()
}

pub fn call_model(
    endpoint: &ModelEndpoint,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<(String, TokenCounts), RefereeError> {
    let global_timeout = duration_fits_instant(endpoint.timeout).then_some(endpoint.timeout);
    let http = cached_http_agent(global_timeout);
    let token = resolve_token(&http, endpoint.provider, None, &endpoint.auth_file, None).map_err(
        |error| match error {
            AuthError::Connection(detail) | AuthError::Retry(detail) => RefereeError::Transient {
                detail,
                usage: None,
            },
            AuthError::Fatal(detail) => RefereeError::Fatal {
                detail,
                usage: None,
            },
        },
    )?;
    let items = [agent::user_message(endpoint.provider, user_prompt)];
    let max_output_tokens = match (endpoint.provider, endpoint.max_output_tokens) {
        (Provider::Anthropic, None) => Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS),
        (_, other) => other,
    };
    let request = Request {
        provider: endpoint.provider,
        api_base: &endpoint.api_base,
        model: &endpoint.model,
        reasoning_effort: &endpoint.reasoning_effort,
        max_output_tokens,
        timeout: global_timeout,
        system_prompt,
        items: &items,
        tool: None,
        session_id: None,
    };
    let reply =
        call_request(&http, &request, Target::Direct { token: &token }).map_err(|failure| {
            match failure {
                Failure::UsageLimit(msg) => RefereeError::UsageLimit(msg),
                Failure::Rejected(detail) | Failure::Fatal(detail) => RefereeError::Fatal {
                    detail,
                    usage: None,
                },
                Failure::Connection(detail) => RefereeError::Transient {
                    detail,
                    usage: None,
                },
                Failure::Retry(retry) => {
                    let usage = retry
                        .usage
                        .map(TokenCounts::from)
                        .filter(|counts| counts.validate("referee usage").is_ok());
                    RefereeError::Transient {
                        detail: retry.reason,
                        usage,
                    }
                }
            }
        })?;
    let text = reply_text(endpoint.provider, &reply.items);
    let counts = TokenCounts::from(reply.usage);
    counts
        .validate("referee usage")
        .map_err(|detail| RefereeError::Transient {
            detail,
            usage: None,
        })?;
    Ok((text, counts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_usd_redacts_dollar_amounts_and_preserves_env_awk_and_latex() {
        assert_eq!(
            redact_usd("spent $42.50 and $1,200.00 in $SMENOS_RUN/$PACKAGE"),
            "spent [redacted] and [redacted] in $SMENOS_RUN/$PACKAGE"
        );
        assert_eq!(redact_usd("awk '{print $1}'"), "awk '{print $1}'");
        assert_eq!(redact_usd("awk '{print $1, $2}'"), "awk '{print $1, $2}'");
        assert_eq!(redact_usd("$3n+1$"), "$3n+1$");
        assert_eq!(redact_usd("$100$"), "$100$");
        assert_eq!(redact_usd("$x_1 + x_2$"), "$x_1 + x_2$");
        assert_eq!(redact_usd("$0.50"), "[redacted]");
        assert_eq!(redact_usd("$12.34"), "[redacted]");
        assert_eq!(redact_usd("$1,000"), "[redacted]");
        assert_eq!(redact_usd("**$12.34**"), "**[redacted]**");
        assert_eq!(redact_usd("$0.05/run"), "[redacted]/run");
        assert_eq!(redact_usd("$200 left"), "[redacted] left");
        assert_eq!(redact_usd("$0.05-$0.10"), "[redacted]-[redacted]");
        assert_eq!(
            redact_usd("cost $5 USD or $25 dollars"),
            "cost [redacted] or [redacted]"
        );
    }

    #[test]
    fn trace_entries_pair_reused_call_ids_per_turn_and_across_afresh_resumes() {
        let usage = agent::model::Usage::default();
        let turn1 = TraceTurn {
            turn: 1,
            at: 100,
            afresh: true,
            input: vec![serde_json::json!({"role": "user", "content": "task"})],
            output: vec![serde_json::json!({
                "role": "assistant",
                "content": "step 1",
                "tool_calls": [{
                    "id": "call_0",
                    "type": "function",
                    "function": {"name": "bash", "arguments": "{\"command\":\"echo first\"}"}
                }]
            })],
            usage,
            incomplete: None,
        };
        let turn2 = TraceTurn {
            turn: 2,
            at: 110,
            afresh: false,
            input: vec![
                turn1.output[0].clone(),
                serde_json::json!({"role": "tool", "tool_call_id": "call_0", "content": "first\n[exit 0, 0.1 s]"}),
            ],
            output: vec![serde_json::json!({
                "role": "assistant",
                "content": "step 2",
                "tool_calls": [{
                    "id": "call_0",
                    "type": "function",
                    "function": {"name": "bash", "arguments": "{\"command\":\"echo second\"}"}
                }]
            })],
            usage,
            incomplete: None,
        };
        let turn3_resumed = TraceTurn {
            turn: 3,
            at: 120,
            afresh: true,
            input: vec![
                serde_json::json!({"role": "user", "content": "task"}),
                turn1.output[0].clone(),
                serde_json::json!({"role": "tool", "tool_call_id": "call_0", "content": "first\n[exit 0, 0.1 s]"}),
                turn2.output[0].clone(),
                serde_json::json!({"role": "tool", "tool_call_id": "call_0", "content": "second\n[exit 0, 0.1 s]"}),
                serde_json::json!({"role": "user", "content": "Continue."}),
            ],
            output: vec![serde_json::json!({
                "role": "assistant",
                "content": "step 3",
                "tool_calls": [{
                    "id": "call_0",
                    "type": "function",
                    "function": {"name": "bash", "arguments": "{\"command\":\"echo third\"}"}
                }]
            })],
            usage,
            incomplete: None,
        };

        let steps = trace_entries_to_steps(&[turn1, turn2, turn3_resumed], true);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].command, "echo first");
        assert_eq!(steps[0].output, "first\n[exit 0, 0.1 s]");
        assert_eq!(steps[1].command, "echo second");
        assert_eq!(steps[1].output, "second\n[exit 0, 0.1 s]");
        assert_eq!(steps[2].command, "echo third");
        assert_eq!(steps[2].output, "[currently running]");
    }

    #[test]
    fn earlier_step_selection_retains_submits_and_nonzero_exits_plus_even_samples() {
        let mk = |cmd: &str, out: &str| DigestStep {
            at: 0,
            thought: String::new(),
            command: cmd.to_owned(),
            output: out.to_owned(),
        };
        let steps = vec![
            mk("ls -la", "ok\n[exit 0, 0.1 s]"),
            mk("cat data.txt", "ok\n[exit 0, 0.1 s]"),
            mk("my_tool run", "boom\n[exit 2, 0.3 s]"),
            mk("cat other.txt", "ok\n[exit 0, 0.1 s]"),
            mk("echo hi && submit answer", "1\n[exit 0, 0.2 s]"),
            mk("sleep 10", "[killed after 10.0 s]"),
            mk("wc -l notes.txt", "ok\n[exit 0, 0.1 s]"),
            mk("echo done", "ok\n[exit 0, 0.1 s]"),
        ];
        assert!(is_submit_command("echo hi && submit answer"));
        assert!(is_submit_command("/run/bin/submit answer"));
        assert!(!is_submit_command("echo submitted"));
        assert!(!has_nonzero_exit("ok\n[exit 0, 0.1 s]"));
        assert!(has_nonzero_exit("boom\n[exit 2, 0.3 s]"));
        assert!(has_nonzero_exit("[killed after 10.0 s]"));
        assert!(has_nonzero_exit("[signal 9, 0.5 s]"));

        let selected = select_earlier_step_indices(&steps, 5);
        assert_eq!(selected, vec![0, 2, 4, 5, 7]);
    }

    #[test]
    fn compute_milestones_aligns_with_withdrawals_ulp_deltas_and_all_objectives() {
        use crate::results::SubmissionAuthor;
        let mk_measure = |number: u64, measure: f64, withdrawn_by: Option<u64>| Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: 1000 + number,
            files: vec!["a".to_owned()],
            verdict: match withdrawn_by {
                None => Verdict::Valid {
                    score: Score::Measure { measure },
                    notes: "ok".to_owned(),
                },
                Some(by) => Verdict::Withdrawn {
                    score: Score::Measure { measure },
                    notes: "w".to_owned(),
                    withdrawn_by: by,
                },
            },
        };

        let withdrawal_seq = vec![
            mk_measure(1, 10.0, Some(4)),
            mk_measure(2, 10.8, None),
            mk_measure(3, 11.5, None),
            mk_measure(4, 5.0, None),
        ];
        let obj_rec = Objective::SingleDirection {
            direction: Direction::Higher,
            min_delta: Some(1.0),
        };
        let m_rec = compute_milestones(&withdrawal_seq, 1, 1, false, &obj_rec);
        assert_eq!(m_rec.get(&1), Some(&"[NEW BEST]"));
        assert_eq!(m_rec.get(&2), None);
        assert_eq!(m_rec.get(&3), Some(&"[NEW BEST]"));
        assert_eq!(m_rec.get(&4), None);

        let ulp_seq = vec![
            mk_measure(1, 9_007_199_254_740_994.0, None),
            mk_measure(2, 9_007_199_254_740_996.0, None),
        ];
        let obj_ulp = Objective::SingleDirection {
            direction: Direction::Higher,
            min_delta: Some(1.5),
        };
        let m_ulp = compute_milestones(&ulp_seq, 1, 1, false, &obj_ulp);
        assert_eq!(m_ulp.get(&1), Some(&"[NEW BEST]"));
        assert_eq!(m_ulp.get(&2), Some(&"[NEW BEST]"));

        let mk_finding = |number: u64, key: &str, sev: &str, withdrawn_by: Option<u64>| Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: 1000 + number,
            files: vec!["a".to_owned()],
            verdict: match withdrawn_by {
                None => Verdict::Valid {
                    score: Score::Finding {
                        dedup_key: key.to_owned(),
                        tags: std::collections::BTreeMap::from([(
                            "severity".to_owned(),
                            sev.to_owned(),
                        )]),
                    },
                    notes: "ok".to_owned(),
                },
                Some(by) => Verdict::Withdrawn {
                    score: Score::Finding {
                        dedup_key: key.to_owned(),
                        tags: std::collections::BTreeMap::from([(
                            "severity".to_owned(),
                            sev.to_owned(),
                        )]),
                    },
                    notes: "superseded".to_owned(),
                    withdrawn_by: by,
                },
            },
        };
        let cat_seq = vec![
            mk_finding(1, "auth/jwt", "medium", Some(2)),
            mk_finding(2, "auth/jwt", "critical", None),
        ];
        let m_cat = compute_milestones(&cat_seq, 1, 1, false, &Objective::Catalog);
        assert_eq!(m_cat.get(&1), Some(&"[NEW FINDING]"));
        assert_eq!(m_cat.get(&2), Some(&"[NEW FINDING]"));
        let line1 = format_eval_line(&cat_seq[0], 1000, m_cat.get(&1).copied());
        assert!(
            line1.contains("severity=medium") && line1.contains("[NEW FINDING]"),
            "expected tags and milestone on withdrawn catalog eval line: {line1}"
        );

        let mk_metrics = |number: u64, a: f64, b: f64, withdrawn_by: Option<u64>| Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: 1000 + number,
            files: vec!["a".to_owned()],
            verdict: match withdrawn_by {
                None => Verdict::Valid {
                    score: Score::Metrics {
                        metrics: std::collections::BTreeMap::from([
                            ("a".to_owned(), a),
                            ("b".to_owned(), b),
                        ]),
                    },
                    notes: "ok".to_owned(),
                },
                Some(by) => Verdict::Withdrawn {
                    score: Score::Metrics {
                        metrics: std::collections::BTreeMap::from([
                            ("a".to_owned(), a),
                            ("b".to_owned(), b),
                        ]),
                    },
                    notes: "w".to_owned(),
                    withdrawn_by: by,
                },
            },
        };
        let par_seq = vec![
            mk_metrics(1, 10.0, 0.0, Some(4)),
            mk_metrics(2, 10.8, 0.0, None),
            mk_metrics(3, 11.5, 0.0, None),
            mk_metrics(4, 5.0, 0.0, None),
        ];
        let obj_par = Objective::ParetoFrontier {
            metrics: std::collections::BTreeMap::from([
                ("a".to_owned(), Direction::Higher),
                ("b".to_owned(), Direction::Higher),
            ]),
            epsilon: std::collections::BTreeMap::from([
                ("a".to_owned(), 1.0),
                ("b".to_owned(), 1.0),
            ]),
            max_entries: None,
        };
        let m_par = compute_milestones(&par_seq, 1, 1, false, &obj_par);
        assert_eq!(m_par.get(&1), Some(&"[NEW FRONTIER]"));
        assert_eq!(m_par.get(&2), None);
        assert_eq!(m_par.get(&3), Some(&"[NEW FRONTIER]"));
        assert_eq!(m_par.get(&4), None);
    }
}
