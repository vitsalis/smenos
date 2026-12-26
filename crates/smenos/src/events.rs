use crate::config::{BatonMode, JOURNAL_FILE_NAME, Prices, SandboxMode};
use crate::fs_safe::{symlink_metadata_nofollow, visit_regular_lines_streaming};
use crate::results::{Judged, SubmissionAuthor, Verdict};
use crate::spend::AgentEpoch;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Write};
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
    let entry_is_symlink = match symlink_metadata_nofollow(&path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "{} never ran; start it with `smenos run`",
                run.display()
            ));
        }
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", path.display()));
        }
    };
    let mut parsed = Vec::new();
    let (complete_bytes, _) = match visit_regular_lines_streaming(&path, |_, line| {
        let record: JournalRecord = serde_json::from_str(line).map_err(|error| {
            format!(
                "{} has a line that is not an event: {error}",
                path.display()
            )
        })?;
        parsed.push(record);
        Ok(())
    }) {
        Ok(result) => result,
        Err(error) => {
            if !entry_is_symlink
                && matches!(
                    symlink_metadata_nofollow(&path),
                    Err(meta_err) if meta_err.kind() == ErrorKind::NotFound
                )
            {
                return Err(format!(
                    "{} never ran; start it with `smenos run`",
                    run.display()
                ));
            }
            return Err(error);
        }
    };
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
    use std::path::PathBuf;

    fn temp_events_dir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "smenos-events-test-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = crate::fs_safe::remove_dir_all_safe(&dir);
        let Ok(()) = crate::config::directory_create(&dir) else {
            panic!("create temp events dir");
        };
        dir
    }

    #[test]
    fn read_events_streaming_surfaces_dangling_and_loop_symlinks_instead_of_never_ran() {
        let missing_dir = temp_events_dir("missing");
        let Err(missing_err) = read_events_streaming(&missing_dir) else {
            panic!("missing journal must fail");
        };
        assert!(missing_err.contains("never ran"), "{missing_err}");
        let _ = crate::fs_safe::remove_dir_all_safe(&missing_dir);

        let dangling_dir = temp_events_dir("dangling");
        let Ok(()) = std::os::unix::fs::symlink(
            dangling_dir.join("does-not-exist"),
            dangling_dir.join(JOURNAL_FILE_NAME),
        ) else {
            panic!("create dangling symlink");
        };
        let Err(dangling_err) = read_events_streaming(&dangling_dir) else {
            panic!("dangling journal symlink must fail");
        };
        assert!(
            !dangling_err.contains("never ran"),
            "dangling symlink must not be masked as never ran: {dangling_err}"
        );
        let _ = crate::fs_safe::remove_dir_all_safe(&dangling_dir);

        let loop_dir = temp_events_dir("loop");
        let loop_path = loop_dir.join(JOURNAL_FILE_NAME);
        let Ok(()) = std::os::unix::fs::symlink(&loop_path, &loop_path) else {
            panic!("create symlink loop");
        };
        let Err(loop_err) = read_events_streaming(&loop_dir) else {
            panic!("symlink loop journal must fail");
        };
        assert!(
            !loop_err.contains("never ran"),
            "symlink loop must not be masked as never ran: {loop_err}"
        );
        let _ = crate::fs_safe::remove_dir_all_safe(&loop_dir);
    }
}
