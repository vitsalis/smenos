use crate::config::{JOURNAL_FILE_NAME, Prices};
use crate::status::Event as RunEvent;
use crate::supervise::{
    AGENT_JOURNAL_FILE_NAME, EVENT_AGENT_MODIFIED, EVENT_AGENT_REPLACED, EVENT_LEG_RESET,
    EVENT_REFEREE_CHECK, EVENT_START, EVENT_STRETCH_TARGET,
};
use agent::{EndReason, JournalEvent, JournalRecord};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const TOKENS_PER_PRICE: f64 = 1_000_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

impl From<agent::model::Usage> for TokenCounts {
    fn from(usage: agent::model::Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            output_tokens: usage.output_tokens,
        }
    }
}

impl TokenCounts {
    pub fn validate(self, context: &str) -> Result<(), String> {
        if self.cached_input_tokens > self.input_tokens {
            return Err(format!(
                "{context} has cached_input_tokens ({}) above input_tokens ({})",
                self.cached_input_tokens, self.input_tokens
            ));
        }
        Ok(())
    }

    pub fn delta_from(self, baseline: TokenCounts, agent: u32) -> Result<TokenCounts, String> {
        self.validate(&format!("agent {agent} token counts"))?;
        baseline.validate(&format!("agent {agent} baseline token counts"))?;
        let (Some(input), Some(cached), Some(output)) = (
            self.input_tokens.checked_sub(baseline.input_tokens),
            self.cached_input_tokens
                .checked_sub(baseline.cached_input_tokens),
            self.output_tokens.checked_sub(baseline.output_tokens),
        ) else {
            return Err(format!(
                "agent {agent} token counts (input={}, cached_input={}, output={}) are below its prior checkpoint (input={}, cached_input={}, output={}); restore agents/{agent}/{AGENT_JOURNAL_FILE_NAME} or fix {JOURNAL_FILE_NAME}",
                self.input_tokens,
                self.cached_input_tokens,
                self.output_tokens,
                baseline.input_tokens,
                baseline.cached_input_tokens,
                baseline.output_tokens,
            ));
        };
        if cached > input {
            return Err(format!(
                "agent {agent} token delta has cached_input_tokens ({cached}) above input_tokens ({input}); restore agents/{agent}/{AGENT_JOURNAL_FILE_NAME} or fix {JOURNAL_FILE_NAME}"
            ));
        }
        let delta = TokenCounts {
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
        };
        assert!(
            delta.cached_input_tokens <= delta.input_tokens,
            "validated token delta has cached_input_tokens <= input_tokens"
        );
        Ok(delta)
    }

    pub fn dollars(self, prices: &Prices) -> Result<f64, String> {
        assert!(
            self.cached_input_tokens <= self.input_tokens,
            "cached_input_tokens cannot exceed input_tokens"
        );
        assert!(
            prices.input.is_finite()
                && prices.input >= 0.0
                && prices.cached_input.is_finite()
                && prices.cached_input >= 0.0
                && prices.output.is_finite()
                && prices.output >= 0.0,
            "prices must be finite and non-negative"
        );
        let dollars = ((self.input_tokens - self.cached_input_tokens) as f64 * prices.input
            + self.cached_input_tokens as f64 * prices.cached_input
            + self.output_tokens as f64 * prices.output)
            / TOKENS_PER_PRICE;
        if !dollars.is_finite() || dollars < 0.0 {
            return Err(format!(
                "computed token spend overflows finite dollars; check prices in config.json and {JOURNAL_FILE_NAME}"
            ));
        }
        Ok(dollars)
    }
}

pub fn add_finite_dollars(total: f64, add: f64, context: &str) -> Result<f64, String> {
    if !total.is_finite() || total < 0.0 || !add.is_finite() || add < 0.0 {
        return Err(format!(
            "{context} has non-finite or negative spend; check prices in config.json and {JOURNAL_FILE_NAME}"
        ));
    }
    let next = total + add;
    if !next.is_finite() {
        return Err(format!(
            "{context} overflows finite dollars; check prices in config.json and {JOURNAL_FILE_NAME}"
        ));
    }
    Ok(next)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentEpoch {
    pub agent: u32,
    pub model: String,
    pub prices: Prices,
    #[serde(flatten)]
    pub tokens: TokenCounts,
}

#[derive(Clone, Debug)]
pub struct ActiveEpoch {
    pub model: String,
    pub prices: Prices,
    pub start_tokens: TokenCounts,
}

#[derive(Clone, Debug, Default)]
pub struct AgentSpendState {
    replaced_dollars: f64,
    prior_session_dollars: f64,
    active_epoch: Option<ActiveEpoch>,
}

fn validate_epoch_prices(prices: &Prices, context: &str) -> Result<(), String> {
    for (price, field) in [
        (prices.input, "input"),
        (prices.cached_input, "cached_input"),
        (prices.output, "output"),
    ] {
        if !price.is_finite() || price < 0.0 {
            return Err(format!(
                "{context} has invalid prices.{field} ({price}); prices must be finite and non-negative"
            ));
        }
    }
    Ok(())
}

impl AgentSpendState {
    pub fn active_epoch(&self) -> Option<&ActiveEpoch> {
        self.active_epoch.as_ref()
    }

    pub fn apply_start_epoch(&mut self, epoch: &AgentEpoch) -> Result<(), String> {
        let context = format!("{JOURNAL_FILE_NAME} start epoch for agent {}", epoch.agent);
        validate_epoch_prices(&epoch.prices, &context)?;
        epoch.tokens.validate(&context)?;
        match &self.active_epoch {
            Some(previous) => {
                let delta = epoch
                    .tokens
                    .delta_from(previous.start_tokens, epoch.agent)?;
                let added = delta.dollars(&previous.prices)?;
                self.prior_session_dollars =
                    add_finite_dollars(self.prior_session_dollars, added, &context)?;
            }
            None => {
                if epoch.tokens != TokenCounts::default() {
                    return Err(format!(
                        "{context} starts a fresh session with non-zero token counts (input={}, cached_input={}, output={})",
                        epoch.tokens.input_tokens,
                        epoch.tokens.cached_input_tokens,
                        epoch.tokens.output_tokens,
                    ));
                }
            }
        }
        self.active_epoch = Some(ActiveEpoch {
            model: epoch.model.clone(),
            prices: epoch.prices.clone(),
            start_tokens: epoch.tokens,
        });
        Ok(())
    }

    pub fn apply_replaced(
        &mut self,
        session_dollars: f64,
        new_epoch: Option<&AgentEpoch>,
        agent: u32,
    ) -> Result<(), String> {
        if !session_dollars.is_finite() || session_dollars < 0.0 {
            return Err(format!(
                "invalid replaced dollars {session_dollars} for agent {agent}"
            ));
        }
        self.replaced_dollars = add_finite_dollars(
            self.replaced_dollars,
            session_dollars,
            &format!("agent {agent} replaced spend"),
        )?;
        self.prior_session_dollars = 0.0;
        self.active_epoch = None;
        if let Some(epoch) = new_epoch {
            self.apply_start_epoch(epoch)?;
        }
        Ok(())
    }

    pub fn current_session_dollars(
        &self,
        live_tokens: TokenCounts,
        fallback_prices: &Prices,
        agent: u32,
    ) -> Result<f64, String> {
        live_tokens.validate(&format!("agent {agent} journal"))?;
        let live_dollars = match &self.active_epoch {
            Some(epoch) => {
                let delta = live_tokens.delta_from(epoch.start_tokens, agent)?;
                delta.dollars(&epoch.prices)?
            }
            None => {
                if live_tokens == TokenCounts::default() {
                    0.0
                } else {
                    live_tokens.dollars(fallback_prices)?
                }
            }
        };
        add_finite_dollars(
            self.prior_session_dollars,
            live_dollars,
            &format!("agent {agent} session spend"),
        )
    }

    pub fn total_dollars(
        &self,
        live_tokens: TokenCounts,
        fallback_prices: &Prices,
        agent: u32,
    ) -> Result<f64, String> {
        let session_dollars = self.current_session_dollars(live_tokens, fallback_prices, agent)?;
        add_finite_dollars(
            self.replaced_dollars,
            session_dollars,
            &format!("agent {agent} total spend"),
        )
    }
}

pub fn agent_spend_state(
    run: &Path,
    events: &[RunEvent],
    agent: u32,
) -> Result<AgentSpendState, String> {
    assert!(agent >= 1, "agent numbers start at 1");
    let mut state = AgentSpendState::default();
    for event in events {
        if event.event == EVENT_START {
            let Some(epochs) = &event.agent_epochs else {
                return Err(format!(
                    "{} has a start event without agent_epochs",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            let mut seen_agents = HashSet::with_capacity(epochs.len());
            let mut matched: Option<&AgentEpoch> = None;
            for epoch in epochs {
                if epoch.agent == 0 {
                    return Err(format!(
                        "{} has a start event with agent_epochs entry for agent 0",
                        run.join(JOURNAL_FILE_NAME).display()
                    ));
                }
                if !seen_agents.insert(epoch.agent) {
                    return Err(format!(
                        "{} has duplicate agent_epochs entry for agent {}",
                        run.join(JOURNAL_FILE_NAME).display(),
                        epoch.agent
                    ));
                }
                if epoch.agent == agent {
                    matched = Some(epoch);
                }
            }
            if let Some(epoch) = matched {
                state.apply_start_epoch(epoch)?;
            }
        } else if (event.event == EVENT_AGENT_REPLACED || event.event == EVENT_LEG_RESET)
            && event.agent == Some(agent)
        {
            let event_name = event.event.as_str();
            let Some(dollars) = event.dollars else {
                return Err(format!(
                    "{} has a {event_name} event for agent {agent} without dollars",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a {event_name} event for agent {agent} with invalid dollars {dollars}",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            state.replaced_dollars = add_finite_dollars(
                state.replaced_dollars,
                dollars,
                &format!("agent {agent} replaced spend"),
            )?;
            state.prior_session_dollars = 0.0;
            state.active_epoch = None;
            if let Some(epoch) = &event.new_epoch {
                if epoch.agent != agent {
                    return Err(format!(
                        "{} has a {event_name} event for agent {agent} with mismatched new_epoch agent {}",
                        run.join(JOURNAL_FILE_NAME).display(),
                        epoch.agent
                    ));
                }
                state.apply_start_epoch(epoch)?;
            }
        } else if event.event == EVENT_AGENT_MODIFIED
            && event.agent == Some(agent)
            && let Some(epoch) = &event.agent_epoch
        {
            if epoch.agent != agent {
                return Err(format!(
                    "{} has an agent_modified event for agent {agent} with mismatched agent_epoch agent {}",
                    run.join(JOURNAL_FILE_NAME).display(),
                    epoch.agent
                ));
            }
            state.apply_start_epoch(epoch)?;
        }
    }
    Ok(state)
}

pub fn referee_spend_total(run: &Path, events: &[RunEvent]) -> Result<f64, String> {
    let mut total = 0.0_f64;
    for event in events {
        if (event.event == EVENT_REFEREE_CHECK || event.event == EVENT_STRETCH_TARGET)
            && let Some(dollars) = event.referee_spend_dollars
        {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a {} event with invalid referee_spend_dollars {dollars}",
                    run.join(JOURNAL_FILE_NAME).display(),
                    event.event
                ));
            }
            total = add_finite_dollars(total, dollars, "referee spend")?;
        }
    }
    Ok(total)
}

pub struct AgentJournal {
    path: PathBuf,
    offset: u64,
    min_end_offset: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    last_context_tokens: u64,
    peak_context_tokens: u64,
    pub last_at: Option<u64>,
    pub tool_calls: u64,
    pub last_event: Option<String>,
    last_end_reason: Option<EndReason>,
    last_end_fatal: bool,
}

impl AgentJournal {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            min_end_offset: 0,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            last_context_tokens: 0,
            peak_context_tokens: 0,
            last_at: None,
            tool_calls: 0,
            last_event: None,
            last_end_reason: None,
            last_end_fatal: false,
        }
    }

    pub fn last_context_tokens(&self) -> u64 {
        self.last_context_tokens
    }

    pub fn peak_context_tokens(&self) -> u64 {
        self.peak_context_tokens
    }

    pub fn tokens(&self) -> TokenCounts {
        TokenCounts {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            output_tokens: self.output_tokens,
        }
    }

    pub fn clear_last_end(&mut self) {
        self.last_end_reason = None;
        self.last_end_fatal = false;
    }

    pub fn mark_process_start(&mut self) -> Result<(), String> {
        self.last_end_reason = None;
        self.last_end_fatal = false;
        let len = match std::fs::metadata(&self.path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(format!("cannot read {}: {error}", self.path.display()));
            }
        };
        self.min_end_offset = self.offset.max(len);
        Ok(())
    }

    pub fn ended_rejected(&self) -> bool {
        self.last_end_reason == Some(EndReason::Rejected)
    }

    pub fn ended_fatal(&self) -> bool {
        self.last_end_reason == Some(EndReason::Failed) && self.last_end_fatal
    }

    pub fn read(&mut self) -> Result<Vec<String>, String> {
        let unreadable = |error| format!("cannot read {}: {error}", self.path.display());
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.clear_last_end();
                return Ok(Vec::new());
            }
            Err(error) => return Err(unreadable(error)),
        };
        let len = file.metadata().map_err(unreadable)?.len();
        if len < self.offset {
            self.clear_last_end();
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(unreadable)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(unreadable)?;
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            self.clear_last_end();
            return Ok(Vec::new());
        };
        let mut line_start = self.offset;
        self.offset += end as u64 + 1;
        let mut rejected = Vec::new();
        for line in bytes[..end].split(|byte| *byte == b'\n') {
            let allow_end = line_start >= self.min_end_offset;
            if let Err(error) = self.line(line, allow_end) {
                self.clear_last_end();
                rejected.push(format!("{error}: {}", String::from_utf8_lossy(line)));
            }
            line_start += line.len() as u64 + 1;
        }
        assert_eq!(
            line_start, self.offset,
            "journal line offsets match read end"
        );
        if end + 1 < bytes.len() {
            self.clear_last_end();
        }
        Ok(rejected)
    }

    fn line(&mut self, line: &[u8], allow_end: bool) -> Result<(), String> {
        let record: JournalRecord = serde_json::from_slice(line)
            .map_err(|error| format!("a journal line is not a JSON event ({error})"))?;
        match &record.event {
            JournalEvent::Model {
                input_tokens,
                cached_input_tokens,
                output_tokens,
                ..
            } => {
                let (input, cached, output) = (*input_tokens, *cached_input_tokens, *output_tokens);
                if cached > input {
                    return Err(
                        "a model event has more cached input tokens than input tokens".to_owned(),
                    );
                }
                let (Some(next_input), Some(next_cached), Some(next_output)) = (
                    self.input_tokens.checked_add(input),
                    self.cached_input_tokens.checked_add(cached),
                    self.output_tokens.checked_add(output),
                ) else {
                    return Err("a model event overflows token counts".to_owned());
                };
                assert!(
                    next_cached <= next_input,
                    "checked model token totals preserve cached_input_tokens <= input_tokens"
                );
                self.input_tokens = next_input;
                self.cached_input_tokens = next_cached;
                self.output_tokens = next_output;
                let context_tokens = input.saturating_add(output);
                self.last_context_tokens = context_tokens;
                self.peak_context_tokens = self.peak_context_tokens.max(context_tokens);
                self.clear_last_end();
            }
            JournalEvent::Tool { .. } => {
                self.tool_calls += 1;
                self.clear_last_end();
            }
            JournalEvent::End { reason, fatal, .. } => {
                self.last_end_reason = allow_end.then_some(*reason);
                self.last_end_fatal = allow_end && *fatal;
            }
            JournalEvent::Retry { .. }
            | JournalEvent::Overflow { .. }
            | JournalEvent::Rejected { .. } => {
                self.clear_last_end();
            }
        }
        if let Some(at) = record.at {
            self.last_at = Some(self.last_at.map_or(at, |previous| previous.max(at)));
        }
        self.last_event = Some(record.event.as_str().to_owned());
        Ok(())
    }
}
