use crate::config::{BatonMode, JOURNAL_FILE_NAME, Prices, SandboxMode};
use crate::fs_safe::visit_regular_lines_streaming;
use crate::results::{Judged, SubmissionAuthor, Verdict};
use crate::spend::AgentEpoch;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const EXIT_CONTINUE: &str = "continue";
pub const EXIT_FINISHED: &str = "finished";
pub const EXIT_RESTART: &str = "restart";
pub const EXIT_ENDED: &str = "ended";
pub const EXIT_REJECTED: &str = "rejected";
pub const EXIT_USAGE_LIMIT: &str = "usage_limit";
pub const EXIT_JUDGE_USAGE_LIMIT: &str = "judge_usage_limit";
pub const EXIT_JUDGE_BUDGET: &str = "judge_budget";
pub const EXIT_STALLED: &str = "stalled";
pub const SESSION_FAULT_REASON: &str = "session_fault";

pub const EVENT_START: &str = "start";
pub const EVENT_END: &str = "end";
pub const EVENT_RUN_EXTENDED: &str = "run_extended";
pub const EVENT_AGENT_START: &str = "agent_start";
pub const EVENT_AGENT_EXIT: &str = "agent_exit";
pub const EVENT_AGENT_FINISHED: &str = "agent_finished";
pub const EVENT_AGENT_WAITING_CAP: &str = "agent_waiting_cap";
pub const EVENT_AGENT_JOURNAL_REJECTED: &str = "agent_journal_rejected";
pub const EVENT_AGENT_QUIESCED: &str = "agent_quiesced";
pub const EVENT_SUBMISSION: &str = "submission";
pub const EVENT_RESULT: &str = "result";
pub const EVENT_WITHDRAWN: &str = "withdrawn";
pub const EVENT_RETRACTED: &str = "retracted";
pub const EVENT_RECORD: &str = "record";
pub const EVENT_RECORD_NONE: &str = "record_none";
pub const EVENT_FRONTIER: &str = "frontier";
pub const EVENT_CATALOG: &str = "catalog";
pub const EVENT_AGENT_REPLACED: &str = "agent_replaced";
pub const EVENT_AGENT_MODIFIED: &str = "agent_modified";
pub const EVENT_LEG_RESET: &str = "leg_reset";
pub const EVENT_REFEREE_CHECK: &str = "referee_check";

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_none_or_zero_f64(value: &Option<f64>) -> bool {
    value.is_none_or(|dollars| dollars == 0.0)
}

mod nullable_opt_string {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Option<String>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(deserializer).map(Some)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunEvent {
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_dollars: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_budget_dollars: Option<f64>,
        agents: u32,
        sandbox: SandboxMode,
        agent_epochs: Vec<AgentEpoch>,
        #[serde(default)]
        names: Vec<Option<String>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        drain: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_submissions: Option<usize>,
    },
    End {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spend_dollars: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "nullable_opt_string"
        )]
        output_last_line: Option<Option<String>>,
    },
    RunExtended {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ends_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_dollars: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_budget_dollars: Option<f64>,
    },
    AgentStart {
        agent: u32,
        #[serde(default)]
        start: u64,
    },
    AgentExit {
        agent: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default)]
        exit: Option<i32>,
        #[serde(default)]
        signal: Option<i32>,
        then: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_restarts: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_seconds: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "nullable_opt_string"
        )]
        output_last_line: Option<Option<String>>,
    },
    AgentFinished {
        agent: u32,
    },
    AgentWaitingCap {
        agent: u32,
        leg: u64,
        reason: String,
    },
    AgentJournalRejected {
        agent: u32,
        error: String,
    },
    AgentQuiesced {
        agent: u32,
        reason: String,
        #[serde(default)]
        triggered_by: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_last_line: Option<String>,
    },
    Submission {
        number: u64,
        agent: u32,
        #[serde(default)]
        leg: u64,
        #[serde(default)]
        leg_number: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baton: Option<BatonMode>,
    },
    Result {
        number: u64,
        #[serde(flatten, with = "crate::results::author_serde")]
        author: Option<SubmissionAuthor>,
        files: Vec<String>,
        #[serde(flatten)]
        verdict: Verdict,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_spend_dollars: Option<f64>,
    },
    Withdrawn {
        number: u64,
        agent: Option<u32>,
        withdrawn_by: u64,
    },
    Retracted {
        number: u64,
        agent: u32,
        leg: u64,
        leg_number: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced_by: Option<u64>,
    },
    Record {
        number: u64,
        agent: Option<u32>,
        measure: f64,
        #[serde(default, skip_serializing_if = "is_none_or_zero_f64")]
        spend_dollars: Option<f64>,
    },
    RecordNone {
        #[serde(default, skip_serializing_if = "is_none_or_zero_f64")]
        spend_dollars: Option<f64>,
    },
    Frontier {
        numbers: Vec<u64>,
        #[serde(default, skip_serializing_if = "is_none_or_zero_f64")]
        spend_dollars: Option<f64>,
    },
    Catalog {
        numbers: Vec<u64>,
        #[serde(default, skip_serializing_if = "is_none_or_zero_f64")]
        spend_dollars: Option<f64>,
    },
    AgentReplaced {
        agent: u32,
        dollars: f64,
        leg: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        live: bool,
        #[serde(default)]
        name: Option<String>,
        model: String,
        prices: Prices,
        input_tokens: u64,
        cached_input_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_write_input_tokens: u64,
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_epoch: Option<AgentEpoch>,
        trace_offset: u64,
    },
    AgentModified {
        agent: u32,
        name: Option<String>,
        model: String,
        task_changed: bool,
        restarted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_epoch: Option<AgentEpoch>,
    },
    LegReset {
        agent: u32,
        from_leg: u64,
        leg: u64,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plateau_score: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnosis: Option<String>,
        model: String,
        prices: Prices,
        input_tokens: u64,
        cached_input_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_write_input_tokens: u64,
        output_tokens: u64,
        dollars: f64,
        new_epoch: AgentEpoch,
        trace_offset: u64,
    },
    RefereeCheck {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leg: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<u64>,
        trigger: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        status: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancelled: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stale_discarded: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actions_count: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plateau_score: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnosis: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        cached_input_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_write_input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        referee_spend_dollars: f64,
    },
}

impl RunEvent {
    pub fn from_judged(judged: &Judged, judge_spend_dollars: Option<f64>) -> Self {
        Self::Result {
            number: judged.number,
            author: judged.author,
            files: judged.files.clone(),
            verdict: judged.verdict.clone(),
            judge_spend_dollars,
        }
    }

    pub fn event_name(&self) -> &'static str {
        match self {
            RunEvent::Start { .. } => EVENT_START,
            RunEvent::End { .. } => EVENT_END,
            RunEvent::RunExtended { .. } => EVENT_RUN_EXTENDED,
            RunEvent::AgentStart { .. } => EVENT_AGENT_START,
            RunEvent::AgentExit { .. } => EVENT_AGENT_EXIT,
            RunEvent::AgentFinished { .. } => EVENT_AGENT_FINISHED,
            RunEvent::AgentWaitingCap { .. } => EVENT_AGENT_WAITING_CAP,
            RunEvent::AgentJournalRejected { .. } => EVENT_AGENT_JOURNAL_REJECTED,
            RunEvent::AgentQuiesced { .. } => EVENT_AGENT_QUIESCED,
            RunEvent::Submission { .. } => EVENT_SUBMISSION,
            RunEvent::Result { .. } => EVENT_RESULT,
            RunEvent::Withdrawn { .. } => EVENT_WITHDRAWN,
            RunEvent::Retracted { .. } => EVENT_RETRACTED,
            RunEvent::Record { .. } => EVENT_RECORD,
            RunEvent::RecordNone { .. } => EVENT_RECORD_NONE,
            RunEvent::Frontier { .. } => EVENT_FRONTIER,
            RunEvent::Catalog { .. } => EVENT_CATALOG,
            RunEvent::AgentReplaced { .. } => EVENT_AGENT_REPLACED,
            RunEvent::AgentModified { .. } => EVENT_AGENT_MODIFIED,
            RunEvent::LegReset { .. } => EVENT_LEG_RESET,
            RunEvent::RefereeCheck { .. } => EVENT_REFEREE_CHECK,
        }
    }

    pub fn agent(&self) -> Option<u32> {
        match self {
            RunEvent::End { agent, .. }
            | RunEvent::Withdrawn { agent, .. }
            | RunEvent::Record { agent, .. }
            | RunEvent::RefereeCheck { agent, .. } => *agent,
            RunEvent::Result { author, .. } => author.map(|a| a.agent),
            RunEvent::AgentStart { agent, .. }
            | RunEvent::AgentExit { agent, .. }
            | RunEvent::AgentFinished { agent }
            | RunEvent::AgentWaitingCap { agent, .. }
            | RunEvent::AgentJournalRejected { agent, .. }
            | RunEvent::AgentQuiesced { agent, .. }
            | RunEvent::Submission { agent, .. }
            | RunEvent::Retracted { agent, .. }
            | RunEvent::AgentReplaced { agent, .. }
            | RunEvent::AgentModified { agent, .. }
            | RunEvent::LegReset { agent, .. } => Some(*agent),
            RunEvent::Start { .. }
            | RunEvent::RunExtended { .. }
            | RunEvent::RecordNone { .. }
            | RunEvent::Frontier { .. }
            | RunEvent::Catalog { .. } => None,
        }
    }

    pub fn is_offline_replace(&self) -> bool {
        matches!(self, RunEvent::AgentReplaced { live: false, .. })
    }
}

impl AsRef<RunEvent> for RunEvent {
    fn as_ref(&self) -> &RunEvent {
        self
    }
}

#[derive(Clone)]
pub struct JournalRecord {
    pub at: u64,
    pub event: RunEvent,
}

impl AsRef<RunEvent> for JournalRecord {
    fn as_ref(&self) -> &RunEvent {
        &self.event
    }
}

impl Serialize for JournalRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.event).map_err(serde::ser::Error::custom)?;
        let Some(obj) = value.as_object_mut() else {
            unreachable!("RunEvent serializes as a JSON object");
        };
        obj.insert("at".to_owned(), Value::from(self.at));
        obj.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for JournalRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut obj = Map::<String, Value>::deserialize(deserializer)?;
        let at_val = obj
            .remove("at")
            .ok_or_else(|| serde::de::Error::missing_field("at"))?;
        let at = at_val
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("field `at` must be a non-negative integer"))?;
        let event = serde_json::from_value::<RunEvent>(Value::Object(obj))
            .map_err(serde::de::Error::custom)?;
        Ok(Self { at, event })
    }
}

pub fn since_epoch() -> Duration {
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    since
}

pub struct Journal {
    file: File,
}

impl Journal {
    pub(crate) fn new(file: File) -> Self {
        Self { file }
    }

    pub fn event(&mut self, event: &RunEvent) -> Result<(), String> {
        self.event_at(event, since_epoch().as_secs())
    }

    pub fn event_at(&mut self, event: &RunEvent, at: u64) -> Result<(), String> {
        let record = JournalRecord {
            at,
            event: event.clone(),
        };
        let Ok(mut line) = serde_json::to_vec(&record) else {
            unreachable!("validated RunEvent serializes to JSON");
        };
        line.push(b'\n');
        self.file
            .write_all(&line)
            .map_err(|error| format!("cannot write {JOURNAL_FILE_NAME}: {error}"))?;
        self.file
            .sync_all()
            .map_err(|error| format!("cannot sync {JOURNAL_FILE_NAME}: {error}"))
    }
}

pub fn read_events_streaming(run: &Path) -> Result<(u64, Vec<JournalRecord>), String> {
    let path = run.join(JOURNAL_FILE_NAME);
    if !path.exists() {
        return Err(format!(
            "{} never ran; start it with `smenos run`",
            run.display()
        ));
    }
    let mut parsed = Vec::new();
    let (complete_bytes, _) = visit_regular_lines_streaming(&path, |_, line| {
        let record: JournalRecord = serde_json::from_str(line).map_err(|error| {
            format!(
                "{} has a line that is not an event: {error}",
                path.display()
            )
        })?;
        parsed.push(record);
        Ok(())
    })?;
    Ok((complete_bytes, parsed))
}

pub fn events(run: &Path) -> Result<Vec<JournalRecord>, String> {
    read_events_streaming(run).map(|(_, parsed)| parsed)
}

pub fn part_last(events: &[JournalRecord]) -> Option<(&JournalRecord, Option<&JournalRecord>)> {
    let index = events
        .iter()
        .rposition(|rec| matches!(rec.event, RunEvent::Start { .. }))?;
    let end = events[index..]
        .iter()
        .find(|rec| matches!(rec.event, RunEvent::End { .. }));
    Some((&events[index], end))
}

pub fn validate_submission_event(
    journal_path: &Path,
    seen_submissions: &mut HashSet<u64>,
    number: u64,
    agent: u32,
    leg: u64,
    leg_number: u64,
) -> Result<(), String> {
    if agent == 0 {
        return Err(format!(
            "{} has a submission event for agent 0; agent numbers start at 1",
            journal_path.display()
        ));
    }
    if number == 0 {
        return Err(format!(
            "{} has a submission event with number 0; submission numbers start at 1",
            journal_path.display()
        ));
    }
    if !seen_submissions.insert(number) {
        return Err(format!(
            "{} has duplicate submission event for number {number}; remove the duplicate event",
            journal_path.display()
        ));
    }
    if leg == 0 || leg_number == 0 {
        return Err(format!(
            "{} has a submission event for number {number} with zero leg or leg_number; leg and leg_number start at 1",
            journal_path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::{FaultKind, Score};
    use crate::spend::TokenCounts;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn all_run_event_variants_round_trip_with_expected_json_keys() {
        let prices = Prices {
            input: 1.0,
            cached_input: 0.1,
            cache_write: None,
            output: 2.0,
        };
        let epoch = AgentEpoch {
            agent: 1,
            model: "gpt-5".to_owned(),
            prices: prices.clone(),
            tokens: TokenCounts::default(),
        };
        let sample_events = vec![
            (
                EVENT_START,
                RunEvent::Start {
                    part: Some(1),
                    ends_at: Some(1600),
                    budget_dollars: Some(25.0),
                    judge_budget_dollars: Some(10.0),
                    agents: 2,
                    sandbox: SandboxMode::Bwrap,
                    agent_epochs: vec![epoch.clone()],
                    names: vec![Some("scout".to_owned()), None],
                    drain: false,
                    max_submissions: None,
                },
            ),
            (
                EVENT_END,
                RunEvent::End {
                    reason: "time".to_owned(),
                    spend_dollars: Some(1.5),
                    agent: None,
                    submission: None,
                    output_last_line: None,
                },
            ),
            (
                EVENT_RUN_EXTENDED,
                RunEvent::RunExtended {
                    ends_at: Some(2000),
                    budget_dollars: Some(50.0),
                    judge_budget_dollars: Some(20.0),
                },
            ),
            (
                EVENT_AGENT_START,
                RunEvent::AgentStart { agent: 1, start: 1 },
            ),
            (
                EVENT_AGENT_EXIT,
                RunEvent::AgentExit {
                    agent: 1,
                    reason: None,
                    exit: Some(0),
                    signal: None,
                    then: EXIT_CONTINUE.to_owned(),
                    window_restarts: None,
                    wait_seconds: None,
                    output_last_line: None,
                },
            ),
            (EVENT_AGENT_FINISHED, RunEvent::AgentFinished { agent: 1 }),
            (
                EVENT_AGENT_WAITING_CAP,
                RunEvent::AgentWaitingCap {
                    agent: 1,
                    leg: 1,
                    reason: "leg_budget".to_owned(),
                },
            ),
            (
                EVENT_AGENT_JOURNAL_REJECTED,
                RunEvent::AgentJournalRejected {
                    agent: 1,
                    error: "bad line".to_owned(),
                },
            ),
            (
                EVENT_AGENT_QUIESCED,
                RunEvent::AgentQuiesced {
                    agent: 1,
                    reason: EXIT_USAGE_LIMIT.to_owned(),
                    triggered_by: 1,
                    output_last_line: Some("quota".to_owned()),
                },
            ),
            (
                EVENT_SUBMISSION,
                RunEvent::Submission {
                    number: 1,
                    agent: 1,
                    leg: 1,
                    leg_number: 1,
                    role: Some("worker".to_owned()),
                    baton: Some(BatonMode::Observe),
                },
            ),
            (
                EVENT_RESULT,
                RunEvent::Result {
                    number: 1,
                    author: Some(SubmissionAuthor {
                        agent: 1,
                        leg: 1,
                        leg_number: 1,
                    }),
                    files: vec!["ans".to_owned()],
                    verdict: Verdict::Valid {
                        score: Score::Measure { measure: 5.0 },
                        withdraws: Vec::new(),
                        withdrawn_by: None,
                        feedback: "ok".to_owned(),
                        summary: Some("host note".to_owned()),
                    },
                    judge_spend_dollars: Some(0.05),
                },
            ),
            (
                EVENT_RESULT,
                RunEvent::Result {
                    number: 0,
                    author: None,
                    files: vec!["ans".to_owned()],
                    verdict: Verdict::Invalid {
                        code: Some("bad_input".to_owned()),
                        feedback: "no".to_owned(),
                        summary: None,
                    },
                    judge_spend_dollars: None,
                },
            ),
            (
                EVENT_RESULT,
                RunEvent::Result {
                    number: 2,
                    author: Some(SubmissionAuthor {
                        agent: 1,
                        leg: 1,
                        leg_number: 2,
                    }),
                    files: vec!["ans".to_owned()],
                    verdict: Verdict::Valid {
                        score: Score::Metrics {
                            metrics: BTreeMap::from([("a".to_owned(), 1.0)]),
                        },
                        withdraws: vec![1],
                        withdrawn_by: None,
                        feedback: "m".to_owned(),
                        summary: None,
                    },
                    judge_spend_dollars: None,
                },
            ),
            (
                EVENT_RESULT,
                RunEvent::Result {
                    number: 3,
                    author: Some(SubmissionAuthor {
                        agent: 1,
                        leg: 1,
                        leg_number: 3,
                    }),
                    files: vec!["ans".to_owned()],
                    verdict: Verdict::JudgeFault {
                        fault: FaultKind::JudgeTimeout,
                        feedback: "timed out".to_owned(),
                    },
                    judge_spend_dollars: None,
                },
            ),
            (
                EVENT_WITHDRAWN,
                RunEvent::Withdrawn {
                    number: 1,
                    agent: Some(1),
                    withdrawn_by: 2,
                },
            ),
            (
                EVENT_RETRACTED,
                RunEvent::Retracted {
                    number: 1,
                    agent: 1,
                    leg: 1,
                    leg_number: 1,
                    replaced_by: Some(2),
                },
            ),
            (
                EVENT_RECORD,
                RunEvent::Record {
                    number: 1,
                    agent: Some(1),
                    measure: 5.0,
                    spend_dollars: Some(0.12),
                },
            ),
            (
                EVENT_RECORD_NONE,
                RunEvent::RecordNone {
                    spend_dollars: None,
                },
            ),
            (
                EVENT_FRONTIER,
                RunEvent::Frontier {
                    numbers: vec![1, 2],
                    spend_dollars: Some(0.25),
                },
            ),
            (
                EVENT_CATALOG,
                RunEvent::Catalog {
                    numbers: vec![3],
                    spend_dollars: None,
                },
            ),
            (
                EVENT_AGENT_REPLACED,
                RunEvent::AgentReplaced {
                    agent: 1,
                    leg: 2,
                    live: true,
                    name: None,
                    model: "gpt-5".to_owned(),
                    prices: prices.clone(),
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 5,
                    dollars: 0.01,
                    new_epoch: Some(epoch.clone()),
                    trace_offset: 128,
                },
            ),
            (
                EVENT_AGENT_MODIFIED,
                RunEvent::AgentModified {
                    agent: 1,
                    name: Some("scout".to_owned()),
                    model: "gpt-5".to_owned(),
                    task_changed: true,
                    restarted: false,
                    agent_epoch: None,
                },
            ),
            (
                EVENT_LEG_RESET,
                RunEvent::LegReset {
                    agent: 1,
                    from_leg: 1,
                    leg: 2,
                    reason: "leg_budget".to_owned(),
                    plateau_score: None,
                    diagnosis: None,
                    model: "gpt-5".to_owned(),
                    prices,
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 5,
                    dollars: 0.01,
                    new_epoch: epoch,
                    trace_offset: 256,
                },
            ),
            (
                EVENT_REFEREE_CHECK,
                RunEvent::RefereeCheck {
                    agent: Some(1),
                    leg: Some(1),
                    tool_calls: Some(8),
                    trigger: "plateau".to_owned(),
                    status: "ok".to_owned(),
                    cancelled: false,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: None,
                    decision: Some("CONTINUE".to_owned()),
                    plateau_score: Some(20),
                    diagnosis: Some("working".to_owned()),
                    error: None,
                    input_tokens: 100,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 20,
                    referee_spend_dollars: 0.001,
                },
            ),
        ];

        for (expected_tag, ev) in sample_events {
            assert_eq!(ev.event_name(), expected_tag);
            let record = JournalRecord {
                at: 12345,
                event: ev,
            };
            let Ok(raw) = serde_json::to_string(&record) else {
                panic!("serialize JournalRecord");
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                panic!("parse JSON value");
            };
            assert_eq!(val["event"], json!(expected_tag));
            assert_eq!(val["at"], json!(12345));
            if expected_tag == EVENT_START {
                assert_eq!(val["names"], json!(["scout", null]));
                assert_eq!(val["judge_budget_dollars"], json!(10.0));
                assert!(val.get("isolated").is_none());
            }
            if expected_tag == EVENT_RUN_EXTENDED {
                assert_eq!(val["judge_budget_dollars"], json!(20.0));
                assert!(val.get("judge_concurrency").is_none());
            }
            if expected_tag == EVENT_AGENT_REPLACED {
                assert!(val.get("name").is_some_and(Value::is_null));
            }
            let Ok(decoded) = serde_json::from_str::<JournalRecord>(&raw) else {
                panic!("deserialize JournalRecord");
            };
            assert_eq!(decoded.at, 12345);
            assert_eq!(decoded.event.event_name(), expected_tag);
        }
    }
}
