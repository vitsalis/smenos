use crate::config::{Direction, Objective, Provider, duration_fits_instant};
use crate::proxy::{AuthError, resolve_host_auth_token};
use crate::results::{self, Judged, Score, Verdict};
use crate::spend::TokenCounts;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ANTHROPIC_MAX_TOKENS: u64 = 4096;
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
    pub auth_base: Option<String>,
    pub auth_file: PathBuf,
    pub max_output_tokens: Option<u64>,
    pub timeout: Duration,
}

#[derive(Debug)]
pub enum RefereeError {
    UsageLimit(String),
    Transient(String),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StretchTier {
    Tight,
    Medium,
    Bold,
}

impl StretchTier {
    pub fn as_str(self) -> &'static str {
        match self {
            StretchTier::Tight => "tight",
            StretchTier::Medium => "medium",
            StretchTier::Bold => "bold",
        }
    }

    fn range_description(self) -> &'static str {
        match self {
            StretchTier::Tight => "tight (1.5% to 3% improvement over the current record)",
            StretchTier::Medium => "medium (4% to 6% improvement over the current record)",
            StretchTier::Bold => "bold (8% to 12% improvement over the current record)",
        }
    }

    fn fallback_fraction(self) -> f64 {
        match self {
            StretchTier::Tight => 0.02,
            StretchTier::Medium => 0.05,
            StretchTier::Bold => 0.09,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StretchOutcome {
    pub tier: StretchTier,
    pub current_record: f64,
    pub target: f64,
    pub fallback: bool,
    pub usage: TokenCounts,
}

pub fn redact_usd(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j].is_ascii_digit()
                    || (bytes[j] == b',' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit())
                {
                    j += 1;
                } else if bytes[j] == b'.' && j + 1 < bytes.len() && bytes[j + 1].is_ascii_digit() {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    break;
                } else {
                    break;
                }
            }
            out.push_str("[redacted]");
            i = j;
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

fn collect_input_tool_outputs(items: &[Value], outputs: &mut HashMap<String, String>) {
    for item in items {
        if item["type"] == "function_call_output" {
            if let (Some(call_id), Some(output)) =
                (item["call_id"].as_str(), item["output"].as_str())
            {
                outputs.insert(call_id.to_owned(), output.to_owned());
            }
            continue;
        }
        if item["role"] == "tool" {
            if let (Some(call_id), Some(output)) =
                (item["tool_call_id"].as_str(), item["content"].as_str())
            {
                outputs.insert(call_id.to_owned(), output.to_owned());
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
                    outputs.insert(call_id.to_owned(), text);
                }
            }
        }
    }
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

fn read_leg_trace_steps(
    trace_path: &Path,
    leg_trace_start_offset: u64,
    leg_start_at: u64,
    agent_is_running: bool,
) -> Vec<DigestStep> {
    let Ok(mut file) = File::open(trace_path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if meta.len() <= leg_trace_start_offset {
        return Vec::new();
    }
    if file.seek(SeekFrom::Start(leg_trace_start_offset)).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    if file.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return Vec::new();
    }
    let Some(last_newline) = raw.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    let entries: Vec<Value> = raw[..last_newline]
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .collect();
    if entries.is_empty() {
        return Vec::new();
    }

    let mut tool_outputs = HashMap::new();
    for entry in &entries {
        if let Some(inputs) = entry["input"].as_array() {
            collect_input_tool_outputs(inputs, &mut tool_outputs);
        }
    }

    let mut steps = Vec::new();
    let total_entries = entries.len();
    for (entry_idx, entry) in entries.iter().enumerate() {
        let at = entry["at"].as_u64().unwrap_or(leg_start_at);
        let Some(outputs) = entry["output"].as_array() else {
            continue;
        };
        let (thought, calls) = extract_entry_thoughts_and_calls(outputs);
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
            let output = match tool_outputs.get(&call_id) {
                Some(out) => out.clone(),
                None if is_last_entry && agent_is_running => "[currently running]".to_owned(),
                None => "[no output traced]".to_owned(),
            };
            steps.push(DigestStep {
                at,
                thought: step_thought,
                command,
                output,
            });
        }
    }
    steps
}

fn is_write_or_submit_command(command: &str) -> bool {
    const KEYWORDS: [&str; 16] = [
        "submit", "retract", ">", "tee ", "cp ", "mv ", "patch", "sed -i", "python", "cargo",
        "rustc", "gcc", "g++", "clang", "make", "cmake",
    ];
    KEYWORDS.iter().any(|kw| command.contains(kw))
}

fn compute_milestones(
    all_results: &[Judged],
    agent: u32,
    current_leg: u64,
    isolated: bool,
    objective: &Objective,
) -> HashMap<u64, &'static str> {
    let mut relevant: Vec<&Judged> = all_results
        .iter()
        .filter(|r| {
            !isolated || r.agent.is_none() || (r.agent == Some(agent) && r.leg == Some(current_leg))
        })
        .collect();
    relevant.sort_by_key(|r| r.number);

    let mut milestones = HashMap::new();
    match objective {
        Objective::SingleDirection {
            direction,
            min_delta,
        } => {
            let threshold = min_delta.unwrap_or(0.0);
            let mut best: Option<f64> = None;
            for r in relevant {
                let Some(measure) = r.measure() else {
                    continue;
                };
                let advances = match (best, direction) {
                    (None, _) => true,
                    (Some(held), Direction::Higher) => measure > held + threshold,
                    (Some(held), Direction::Lower) => measure < held - threshold,
                };
                if advances {
                    best = Some(measure);
                    milestones.insert(r.number, "[NEW BEST]");
                }
            }
        }
        Objective::ParetoFrontier { .. } => {
            let mut prefix: Vec<&Judged> = Vec::new();
            for r in relevant {
                prefix.push(r);
                if r.metrics().is_some()
                    && results::frontier(prefix.iter().copied(), objective)
                        .iter()
                        .any(|entry| entry.number == r.number)
                {
                    milestones.insert(r.number, "[NEW FRONTIER]");
                }
            }
        }
        Objective::Catalog => {
            let mut seen_keys = HashSet::new();
            for r in relevant {
                if let Some((dedup_key, _)) = r.finding()
                    && seen_keys.insert(dedup_key)
                {
                    milestones.insert(r.number, "[NEW FINDING]");
                }
            }
        }
    }
    milestones
}

fn format_eval_line(result: &Judged, base_at: u64, milestone: Option<&str>) -> String {
    let mins = result.at.saturating_sub(base_at) / SECONDS_PER_MINUTE;
    let leg_num = result.leg_number.unwrap_or(result.number);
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
                Score::Finding { dedup_key, .. } => format!("dedup_key={dedup_key}"),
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

#[allow(clippy::too_many_arguments)]
pub fn build_leg_digest(
    trace_path: &Path,
    leg_trace_start_offset: u64,
    leg_start_at: u64,
    agent_is_running: bool,
    agent: u32,
    current_leg: u64,
    isolated: bool,
    objective: &Objective,
    all_results: &[Judged],
) -> String {
    let steps = read_leg_trace_steps(
        trace_path,
        leg_trace_start_offset,
        leg_start_at,
        agent_is_running,
    );
    let mut leg_evals: Vec<&Judged> = all_results
        .iter()
        .filter(|r| r.agent == Some(agent) && r.leg == Some(current_leg))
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
        let earlier_steps: Vec<(usize, DigestStep)> = steps[..recent_step_start]
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, step)| is_write_or_submit_command(&step.command))
            .collect();
        let sampled_earlier = even_sample(&earlier_steps, MAX_SAMPLED_EARLIER_STEPS);
        if !sampled_earlier.is_empty() {
            let lines: Vec<String> = sampled_earlier
                .iter()
                .map(|(idx, step)| format_step_line(*idx, step, base_at))
                .collect();
            sections.push(format!(
                "Earlier write and submit steps:\n{}",
                lines.join("\n")
            ));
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
    let parsed: RawRefereeVerdict = serde_json::from_str(json_slice).map_err(|error| {
        RefereeError::Transient(format!("referee response is not valid JSON: {error}"))
    })?;
    let decision = match parsed.decision.trim() {
        "CONTINUE" => RefereeDecision::Continue,
        "RESET" => RefereeDecision::Reset,
        other => {
            return Err(RefereeError::Transient(format!(
                "referee decision {other:?} is neither CONTINUE nor RESET"
            )));
        }
    };
    if parsed.plateau_score > 100 {
        return Err(RefereeError::Transient(format!(
            "referee plateau_score {} is outside 0..=100",
            parsed.plateau_score
        )));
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

pub fn select_stretch_tier(
    agent: u32,
    new_leg: u64,
    total_agents: u32,
    isolated: bool,
    effective_stalls: u32,
) -> StretchTier {
    assert!(agent >= 1, "agent number is 1-indexed");
    assert!(new_leg >= 1, "leg number is 1-indexed");
    assert!(total_agents >= 1, "total_agents is at least 1");
    let base_idx = ((agent as usize - 1) + (new_leg as usize - 1)) % 3;
    let mut tier = match base_idx {
        0 => StretchTier::Tight,
        1 => StretchTier::Medium,
        _ => StretchTier::Bold,
    };
    if (total_agents == 1 || isolated) && tier == StretchTier::Medium {
        tier = StretchTier::Tight;
    }
    if effective_stalls == 1 {
        if tier == StretchTier::Bold {
            tier = StretchTier::Medium;
        }
    } else if effective_stalls >= 2 {
        tier = StretchTier::Tight;
    }
    tier
}

pub fn record_trajectory<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    direction: Direction,
    min_delta: Option<f64>,
) -> Vec<f64> {
    let threshold = min_delta.unwrap_or(0.0);
    let mut valid: Vec<(u64, f64)> = results
        .into_iter()
        .filter_map(|r| r.measure().map(|m| (r.number, m)))
        .collect();
    valid.sort_by_key(|&(num, _)| num);
    let mut trajectory = Vec::new();
    for (_, measure) in valid {
        let advances = match (trajectory.last().copied(), direction) {
            (None, _) => true,
            (Some(held), Direction::Higher) => measure > held + threshold,
            (Some(held), Direction::Lower) => measure < held - threshold,
        };
        if advances {
            trajectory.push(measure);
        }
    }
    trajectory
}

pub fn is_valid_stretch_target(
    target: f64,
    current_best: f64,
    direction: Direction,
    min_delta: Option<f64>,
) -> bool {
    if !target.is_finite() {
        return false;
    }
    let threshold = min_delta.unwrap_or(0.0);
    match direction {
        Direction::Higher => target > current_best + threshold,
        Direction::Lower => {
            if current_best > 0.0 && target <= 0.0 {
                return false;
            }
            target < current_best - threshold
        }
    }
}

fn clean_float_noise(value: f64) -> Option<f64> {
    format!("{value:.8}").parse::<f64>().ok()
}

pub fn fallback_stretch_target(
    current_best: f64,
    direction: Direction,
    min_delta: Option<f64>,
    tier: StretchTier,
) -> f64 {
    assert!(current_best.is_finite(), "current_best must be finite");
    let pct = tier.fallback_fraction();
    let threshold = min_delta.unwrap_or(0.0);
    let raw = match direction {
        Direction::Higher => {
            let base = if current_best > 0.0 {
                current_best * (1.0 + pct)
            } else if current_best < 0.0 {
                current_best * (1.0 - pct)
            } else {
                pct
            };
            if base > current_best + threshold {
                base
            } else {
                current_best + threshold + pct.max(threshold * pct).max(1e-6)
            }
        }
        Direction::Lower => {
            if current_best > 0.0 {
                let scaled = current_best * (1.0 - pct);
                if scaled < current_best - threshold && scaled > 0.0 {
                    scaled
                } else if current_best > threshold {
                    (current_best - threshold) * (1.0 - pct)
                } else {
                    current_best * 0.5
                }
            } else if current_best < 0.0 {
                let scaled = current_best * (1.0 + pct);
                if scaled < current_best - threshold {
                    scaled
                } else {
                    current_best - threshold - pct.max(threshold * pct).max(1e-6)
                }
            } else {
                -(threshold + pct.max(1e-6))
            }
        }
    };
    if let Some(cleaned) = clean_float_noise(raw)
        && is_valid_stretch_target(cleaned, current_best, direction, min_delta)
    {
        return cleaned;
    }
    raw
}

fn parse_stretch_target_json(raw: &str) -> Option<f64> {
    let json_slice = strip_code_fences(raw);
    let parsed: Value = serde_json::from_str(json_slice).ok()?;
    parsed.get("stretch_target")?.as_f64()
}

pub fn generate_stretch_target(
    endpoint: &ModelEndpoint,
    problem: &str,
    direction: Direction,
    min_delta: Option<f64>,
    trajectory: &[f64],
    tier: StretchTier,
) -> Result<StretchOutcome, RefereeError> {
    let Some(&current_best) = trajectory.last() else {
        unreachable!("stretch target requires a non-empty record trajectory");
    };
    let dir_str = match direction {
        Direction::Higher => "higher",
        Direction::Lower => "lower",
    };
    let system_prompt = "You set a numeric stretch target for the next clean leg of an optimization agent. Respond with a single JSON object {\"stretch_target\": <number>} and no prose.";
    let summary = truncate_chars(problem, PROBLEM_SUMMARY_CHARS);
    let traj_json =
        serde_json::to_string(trajectory).unwrap_or_else(|_| format!("[{current_best}]"));
    let user_prompt = format!(
        "Problem summary:\n{summary}\n\n\
         Optimization direction: {dir_str} is better.\n\
         Chronological record trajectory: {traj_json}\n\
         Current record: {current_best}\n\
         Target tier: {}\n\n\
         Return strict JSON: {{\"stretch_target\": <number>}}",
        tier.range_description()
    );

    match call_model(endpoint, system_prompt, &user_prompt) {
        Ok((text, usage)) => {
            if let Some(candidate) = parse_stretch_target_json(&text)
                && is_valid_stretch_target(candidate, current_best, direction, min_delta)
            {
                return Ok(StretchOutcome {
                    tier,
                    current_record: current_best,
                    target: candidate,
                    fallback: false,
                    usage,
                });
            }
            let target = fallback_stretch_target(current_best, direction, min_delta, tier);
            Ok(StretchOutcome {
                tier,
                current_record: current_best,
                target,
                fallback: true,
                usage,
            })
        }
        Err(RefereeError::UsageLimit(msg)) => Err(RefereeError::UsageLimit(msg)),
        Err(RefereeError::Transient(_)) => {
            let target = fallback_stretch_target(current_best, direction, min_delta, tier);
            Ok(StretchOutcome {
                tier,
                current_record: current_best,
                target,
                fallback: true,
                usage: TokenCounts::default(),
            })
        }
    }
}

fn build_http_agent(timeout: Duration) -> ureq::Agent {
    let global_timeout = duration_fits_instant(timeout).then_some(timeout);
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

fn extract_error_message(raw_body: &str, holders: &[&Value]) -> String {
    holders
        .iter()
        .find_map(|holder| holder["error"]["message"].as_str())
        .unwrap_or(raw_body)
        .to_owned()
}

fn is_sse_response(content_type: Option<&str>, body_preview: &str) -> bool {
    if content_type.is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream")) {
        return true;
    }
    let trimmed = body_preview.trim_start();
    trimmed.starts_with("data:") || trimmed.starts_with("event:") || trimmed.starts_with(':')
}

pub fn call_model(
    endpoint: &ModelEndpoint,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<(String, TokenCounts), RefereeError> {
    let http = build_http_agent(endpoint.timeout);
    let token = resolve_host_auth_token(
        &http,
        endpoint.provider,
        endpoint.auth_base.as_deref(),
        &endpoint.auth_file,
    )
    .map_err(|err| match err {
        AuthError::Connection(msg) | AuthError::Retry(msg) | AuthError::Fatal(msg) => {
            RefereeError::Transient(msg)
        }
    })?;

    match endpoint.provider {
        Provider::OpenAiResponses => {
            call_openai(&http, endpoint, &token, system_prompt, user_prompt)
        }
        Provider::Anthropic => call_anthropic(&http, endpoint, &token, system_prompt, user_prompt),
        Provider::OpenRouter => {
            call_openrouter(&http, endpoint, &token, system_prompt, user_prompt)
        }
    }
}

fn parse_openai_usage(raw: &Value) -> Result<TokenCounts, RefereeError> {
    let input_tokens = raw["input_tokens"]
        .as_u64()
        .ok_or_else(|| RefereeError::Transient(format!("missing openai input_tokens in {raw}")))?;
    let cached_input_tokens = raw["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let output_tokens = raw["output_tokens"]
        .as_u64()
        .ok_or_else(|| RefereeError::Transient(format!("missing openai output_tokens in {raw}")))?;
    let counts = TokenCounts {
        input_tokens,
        cached_input_tokens,
        output_tokens,
    };
    counts
        .validate("referee openai usage")
        .map_err(RefereeError::Transient)?;
    Ok(counts)
}

fn extract_openai_output_text(items: &[Value]) -> String {
    items
        .iter()
        .filter(|item| item["type"] == "message")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "output_text")
        .filter_map(|part| part["text"].as_str())
        .collect()
}

fn call_openai(
    http: &ureq::Agent,
    endpoint: &ModelEndpoint,
    token: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<(String, TokenCounts), RefereeError> {
    let url = format!("{}/responses", endpoint.api_base.trim_end_matches('/'));
    let mut payload = json!({
        "model": endpoint.model,
        "instructions": system_prompt,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": user_prompt }],
        }],
        "reasoning": { "effort": endpoint.reasoning_effort },
        "store": false,
        "stream": true,
    });
    if let Some(max_tokens) = endpoint.max_output_tokens {
        payload["max_output_tokens"] = json!(max_tokens);
    }
    let response = http
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream, application/json")
        .send(payload.to_string())
        .map_err(|err| {
            RefereeError::Transient(format!("referee request to {url} failed: {err}"))
        })?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if status != 200 {
        let body = response.into_body().read_to_string().map_err(|err| {
            RefereeError::Transient(format!("status {status}, body unread: {err}"))
        })?;
        if body.contains(USAGE_LIMIT_CODE) {
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            return Err(RefereeError::UsageLimit(extract_error_message(
                &body,
                &[&parsed],
            )));
        }
        return Err(RefereeError::Transient(format!(
            "referee API answered {status}: {body}"
        )));
    }
    let body = response
        .into_body()
        .read_to_string()
        .map_err(|err| RefereeError::Transient(format!("cannot read referee body: {err}")))?;
    if !is_sse_response(content_type.as_deref(), &body) {
        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            RefereeError::Transient(format!("referee response is not JSON: {err}"))
        })?;
        if body.contains(USAGE_LIMIT_CODE) {
            return Err(RefereeError::UsageLimit(extract_error_message(
                &body,
                &[&parsed],
            )));
        }
        let text = if let Some(items) = parsed["output"].as_array() {
            extract_openai_output_text(items)
        } else {
            parsed["output_text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        let usage = parse_openai_usage(&parsed["usage"])?;
        return Ok((text, usage));
    }

    let mut items = Vec::new();
    let mut delta_text = String::new();
    let mut data = String::new();
    for line in BufReader::new(body.as_bytes()).lines() {
        let line = line.map_err(|err| RefereeError::Transient(format!("stream read: {err}")))?;
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
            continue;
        }
        if !line.is_empty() || data.is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(&data)
            .map_err(|err| RefereeError::Transient(format!("stream event not JSON: {err}")))?;
        match event["type"].as_str() {
            Some("response.output_text.delta") => {
                if let Some(delta) = event["delta"].as_str() {
                    delta_text.push_str(delta);
                }
            }
            Some("response.output_item.done") => {
                items.push(event["item"].clone());
            }
            Some("response.completed" | "response.incomplete") => {
                let mut text = extract_openai_output_text(&items);
                if text.is_empty()
                    && let Some(resp_items) = event["response"]["output"].as_array()
                {
                    text = extract_openai_output_text(resp_items);
                }
                if text.is_empty() {
                    text = delta_text;
                }
                let usage = parse_openai_usage(&event["response"]["usage"])?;
                return Ok((text, usage));
            }
            Some("response.failed" | "error") => {
                if data.contains(USAGE_LIMIT_CODE) {
                    return Err(RefereeError::UsageLimit(extract_error_message(
                        &data,
                        &[&event, &event["response"]],
                    )));
                }
                return Err(RefereeError::Transient(format!(
                    "referee stream error: {data}"
                )));
            }
            _ => {}
        }
        data.clear();
    }
    Err(RefereeError::Transient(
        "referee stream ended before response.completed".to_owned(),
    ))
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
        if let Some(v) = raw["input_tokens"].as_u64() {
            self.input_tokens = Some(v);
        }
        if let Some(v) = raw["cache_creation_input_tokens"].as_u64() {
            self.cache_creation_input_tokens = v;
        }
        if let Some(v) = raw["cache_read_input_tokens"].as_u64() {
            self.cache_read_input_tokens = v;
        }
        if let Some(v) = raw["output_tokens"].as_u64() {
            self.output_tokens = Some(v);
        }
    }

    fn finish(self) -> Result<TokenCounts, RefereeError> {
        let (Some(uncached), Some(output_tokens)) = (self.input_tokens, self.output_tokens) else {
            return Err(RefereeError::Transient(
                "incomplete anthropic usage counts".to_owned(),
            ));
        };
        let input_tokens = uncached
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens);
        let counts = TokenCounts {
            input_tokens,
            cached_input_tokens: self.cache_read_input_tokens,
            output_tokens,
        };
        counts
            .validate("referee anthropic usage")
            .map_err(RefereeError::Transient)?;
        Ok(counts)
    }
}

fn call_anthropic(
    http: &ureq::Agent,
    endpoint: &ModelEndpoint,
    token: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<(String, TokenCounts), RefereeError> {
    let url = format!("{}/messages", endpoint.api_base.trim_end_matches('/'));
    let max_tokens = endpoint
        .max_output_tokens
        .unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
    let mut payload = json!({
        "model": endpoint.model,
        "max_tokens": max_tokens,
        "messages": [{
            "role": "user",
            "content": [{ "type": "text", "text": user_prompt }],
        }],
        "cache_control": { "type": "ephemeral" },
        "stream": true,
    });
    if !system_prompt.is_empty() {
        payload["system"] = json!([{ "type": "text", "text": system_prompt }]);
    }
    if matches!(endpoint.reasoning_effort.as_str(), "none" | "off") {
        payload["thinking"] = json!({ "type": "disabled" });
    } else {
        payload["thinking"] = json!({ "type": "adaptive" });
        payload["output_config"] = json!({ "effort": endpoint.reasoning_effort });
    }
    let response = http
        .post(&url)
        .header("x-api-key", token)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream, application/json")
        .send(payload.to_string())
        .map_err(|err| {
            RefereeError::Transient(format!("referee request to {url} failed: {err}"))
        })?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = response
        .into_body()
        .read_to_string()
        .map_err(|err| RefereeError::Transient(format!("status {status}, body unread: {err}")))?;
    if status != 200 {
        if status == 402 {
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            return Err(RefereeError::UsageLimit(extract_error_message(
                &body,
                &[&parsed],
            )));
        }
        return Err(RefereeError::Transient(format!(
            "referee API answered {status}: {body}"
        )));
    }
    if !is_sse_response(content_type.as_deref(), &body) {
        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            RefereeError::Transient(format!("referee response is not JSON: {err}"))
        })?;
        let text: String = parsed["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let mut usage = AnthropicUsage::default();
        usage.update(&parsed["usage"]);
        return Ok((text, usage.finish()?));
    }

    let mut texts: BTreeMap<usize, String> = BTreeMap::new();
    let mut usage = AnthropicUsage::default();
    let mut data = String::new();
    for line in BufReader::new(body.as_bytes()).lines() {
        let line = line.map_err(|err| RefereeError::Transient(format!("stream read: {err}")))?;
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
            .map_err(|err| RefereeError::Transient(format!("stream event not JSON: {err}")))?;
        match event["type"].as_str() {
            Some("message_start") => usage.update(&event["message"]["usage"]),
            Some("content_block_start") => {
                if let Some(idx) = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    && event["content_block"]["type"] == "text"
                    && let Some(initial) = event["content_block"]["text"].as_str()
                {
                    texts.insert(idx, initial.to_owned());
                }
            }
            Some("content_block_delta") => {
                if let Some(idx) = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    && event["delta"]["type"] == "text_delta"
                    && let Some(delta) = event["delta"]["text"].as_str()
                {
                    texts.entry(idx).or_default().push_str(delta);
                }
            }
            Some("message_delta") => usage.update(&event["usage"]),
            Some("message_stop") => {
                let text: String = texts.into_values().collect();
                return Ok((text, usage.finish()?));
            }
            Some("error") => {
                return Err(RefereeError::Transient(format!(
                    "referee stream error: {data}"
                )));
            }
            _ => {}
        }
        data.clear();
    }
    Err(RefereeError::Transient(
        "referee stream ended before message_stop".to_owned(),
    ))
}

fn parse_openrouter_usage(raw: &Value) -> Result<TokenCounts, RefereeError> {
    let input_tokens = raw["prompt_tokens"].as_u64().ok_or_else(|| {
        RefereeError::Transient(format!("missing openrouter prompt_tokens in {raw}"))
    })?;
    let cached_input_tokens = raw["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let output_tokens = raw["completion_tokens"].as_u64().ok_or_else(|| {
        RefereeError::Transient(format!("missing openrouter completion_tokens in {raw}"))
    })?;
    let counts = TokenCounts {
        input_tokens,
        cached_input_tokens,
        output_tokens,
    };
    counts
        .validate("referee openrouter usage")
        .map_err(RefereeError::Transient)?;
    Ok(counts)
}

fn call_openrouter(
    http: &ureq::Agent,
    endpoint: &ModelEndpoint,
    token: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<(String, TokenCounts), RefereeError> {
    let url = format!(
        "{}/chat/completions",
        endpoint.api_base.trim_end_matches('/')
    );
    let reasoning_effort = match endpoint.reasoning_effort.as_str() {
        "none" | "off" => "none",
        other => other,
    };
    let mut messages = Vec::new();
    if !system_prompt.is_empty() {
        messages.push(json!({ "role": "system", "content": system_prompt }));
    }
    messages.push(json!({ "role": "user", "content": user_prompt }));
    let mut payload = json!({
        "model": endpoint.model,
        "messages": messages,
        "reasoning": { "effort": reasoning_effort },
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_tokens) = endpoint.max_output_tokens {
        payload["max_tokens"] = json!(max_tokens);
    }
    let response = http
        .post(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream, application/json")
        .send(payload.to_string())
        .map_err(|err| {
            RefereeError::Transient(format!("referee request to {url} failed: {err}"))
        })?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = response
        .into_body()
        .read_to_string()
        .map_err(|err| RefereeError::Transient(format!("status {status}, body unread: {err}")))?;
    if status != 200 {
        if status == 402 {
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            return Err(RefereeError::UsageLimit(extract_error_message(
                &body,
                &[&parsed],
            )));
        }
        return Err(RefereeError::Transient(format!(
            "referee API answered {status}: {body}"
        )));
    }
    if !is_sse_response(content_type.as_deref(), &body) {
        let parsed: Value = serde_json::from_str(&body).map_err(|err| {
            RefereeError::Transient(format!("referee response is not JSON: {err}"))
        })?;
        if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
            let is_402 =
                err_obj["code"].as_u64() == Some(402) || err_obj["code"].as_str() == Some("402");
            if is_402 {
                return Err(RefereeError::UsageLimit(extract_error_message(
                    &body,
                    &[&parsed],
                )));
            }
            return Err(RefereeError::Transient(format!(
                "referee API error: {body}"
            )));
        }
        let text = parsed["choices"]
            .as_array()
            .and_then(|c| c.first())
            .and_then(|c| c["message"]["content"].as_str())
            .unwrap_or_default()
            .to_owned();
        let usage = parse_openrouter_usage(&parsed["usage"])?;
        return Ok((text, usage));
    }

    let mut content = String::new();
    let mut raw_usage: Option<Value> = None;
    let mut data = String::new();
    let mut process_chunk = |chunk: &str| -> Result<bool, RefereeError> {
        if chunk.trim() == "[DONE]" {
            return Ok(true);
        }
        let event: Value = serde_json::from_str(chunk)
            .map_err(|err| RefereeError::Transient(format!("stream event not JSON: {err}")))?;
        if let Some(err_obj) = event.get("error").filter(|v| !v.is_null()) {
            let is_402 =
                err_obj["code"].as_u64() == Some(402) || err_obj["code"].as_str() == Some("402");
            if is_402 {
                return Err(RefereeError::UsageLimit(extract_error_message(
                    chunk,
                    &[&event],
                )));
            }
            return Err(RefereeError::Transient(format!(
                "referee stream error: {chunk}"
            )));
        }
        if event.get("usage").is_some_and(Value::is_object) {
            raw_usage = Some(event["usage"].clone());
        }
        if let Some(text) = event["choices"]
            .as_array()
            .and_then(|c| c.first())
            .and_then(|c| c["delta"]["content"].as_str())
        {
            content.push_str(text);
        }
        Ok(false)
    };

    for line in BufReader::new(body.as_bytes()).lines() {
        let line = line.map_err(|err| RefereeError::Transient(format!("stream read: {err}")))?;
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
        let done = process_chunk(&data)?;
        data.clear();
        if done {
            break;
        }
    }
    if !data.is_empty() && data.trim() != "[DONE]" {
        let _ = process_chunk(&data)?;
    }
    let Some(usage_val) = raw_usage else {
        return Err(RefereeError::Transient(
            "openrouter stream carried no usage counts".to_owned(),
        ));
    };
    Ok((content, parse_openrouter_usage(&usage_val)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_usd_redacts_dollar_amounts_and_preserves_env_vars() {
        assert_eq!(
            redact_usd("spent $42.50 and $1,200.00 in $SMENOS_RUN/$PACKAGE"),
            "spent [redacted] and [redacted] in $SMENOS_RUN/$PACKAGE"
        );
    }

    #[test]
    fn stretch_tier_selection_respects_rotation_isolation_and_stall_cooling() {
        assert_eq!(select_stretch_tier(1, 1, 3, false, 0), StretchTier::Tight);
        assert_eq!(select_stretch_tier(1, 2, 3, false, 0), StretchTier::Medium);
        assert_eq!(select_stretch_tier(1, 3, 3, false, 0), StretchTier::Bold);
        assert_eq!(select_stretch_tier(1, 2, 1, false, 0), StretchTier::Tight);
        assert_eq!(select_stretch_tier(1, 2, 3, true, 0), StretchTier::Tight);
        assert_eq!(select_stretch_tier(1, 3, 3, false, 1), StretchTier::Medium);
        assert_eq!(select_stretch_tier(1, 3, 3, false, 2), StretchTier::Tight);
        assert_eq!(select_stretch_tier(1, 2, 3, false, 3), StretchTier::Tight);
    }

    #[test]
    fn fallback_stretch_target_is_always_strictly_better_and_positive_when_lower() {
        let t_low = fallback_stretch_target(10.0, Direction::Lower, None, StretchTier::Tight);
        assert!((t_low - 9.8).abs() < 1e-9);
        assert!(is_valid_stretch_target(t_low, 10.0, Direction::Lower, None));

        let t_high = fallback_stretch_target(100.0, Direction::Higher, None, StretchTier::Bold);
        assert!((t_high - 109.0).abs() < 1e-9);
        assert!(is_valid_stretch_target(
            t_high,
            100.0,
            Direction::Higher,
            None
        ));

        let neg_low = fallback_stretch_target(-10.0, Direction::Lower, None, StretchTier::Medium);
        assert!((neg_low - -10.5).abs() < 1e-9);
        assert!(is_valid_stretch_target(
            neg_low,
            -10.0,
            Direction::Lower,
            None
        ));
    }
}
