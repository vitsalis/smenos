use crate::config::{AGENTS_DIRECTORY_NAME, JOURNAL_FILE_NAME, PROXY_USAGE_DIRECTORY_NAME, Prices};
use crate::events::RunEvent;
use crate::fs_safe::{
    agent_journal_len_nofollow, open_agent_journal_nofollow, read_optional_regular_nofollow,
};
use crate::supervise::AGENT_JOURNAL_FILE_NAME;
use agent::{EndReason, JournalEvent, JournalRecord as AgentJournalRecord};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const TOKENS_PER_PRICE: f64 = 1_000_000.0;
const AGENT_JOURNAL_READ_BYTES_MAX: u64 = 16 * 1024 * 1024;
const AGENT_JOURNAL_LINE_BYTES_MAX: usize = 1024 * 1024;
const AGENT_JOURNAL_REJECTED_PER_READ_MAX: usize = 1024;
pub(crate) const PROXY_USAGE_BYTES_MAX: u64 = 64 * 1024;
pub const JUDGE_USAGE_FILE_NAME: &str = "judge.json";

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_zero_tokens(tokens: &TokenCounts) -> bool {
    *tokens == TokenCounts::default()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxyUsageSnapshot {
    #[serde(flatten)]
    pub tokens: TokenCounts,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub peak_context_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub settled_dollars: f64,
    #[serde(default, skip_serializing_if = "is_zero_tokens")]
    pub priced_tokens: TokenCounts,
}

impl ProxyUsageSnapshot {
    pub fn spent_dollars(&self, current_prices: &Prices) -> Result<f64, String> {
        validate_epoch_prices(current_prices, "judge_model prices")?;
        let unpriced = self.tokens.saturating_delta_from(self.priced_tokens);
        let unpriced_dollars = unpriced.dollars(current_prices)?;
        add_finite_dollars(self.settled_dollars, unpriced_dollars, "judge spend")
    }
}

impl From<agent::model::Usage> for TokenCounts {
    fn from(usage: agent::model::Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_input_tokens: usage.cache_write_input_tokens,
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
        if self.cache_write_input_tokens > self.input_tokens - self.cached_input_tokens {
            return Err(format!(
                "{context} has cached_input_tokens ({}) + cache_write_input_tokens ({}) above input_tokens ({})",
                self.cached_input_tokens, self.cache_write_input_tokens, self.input_tokens
            ));
        }
        Ok(())
    }

    pub fn saturating_delta_from(self, baseline: TokenCounts) -> TokenCounts {
        let input = self.input_tokens.saturating_sub(baseline.input_tokens);
        let cached = self
            .cached_input_tokens
            .saturating_sub(baseline.cached_input_tokens)
            .min(input);
        let cache_write = self
            .cache_write_input_tokens
            .saturating_sub(baseline.cache_write_input_tokens)
            .min(input - cached);
        let output = self.output_tokens.saturating_sub(baseline.output_tokens);
        TokenCounts {
            input_tokens: input,
            cached_input_tokens: cached,
            cache_write_input_tokens: cache_write,
            output_tokens: output,
        }
    }

    pub fn delta_from(self, baseline: TokenCounts, agent: u32) -> Result<TokenCounts, String> {
        self.validate(&format!("agent {agent} token counts"))?;
        baseline.validate(&format!("agent {agent} baseline token counts"))?;
        let (Some(input), Some(cached), Some(cache_write), Some(output)) = (
            self.input_tokens.checked_sub(baseline.input_tokens),
            self.cached_input_tokens
                .checked_sub(baseline.cached_input_tokens),
            self.cache_write_input_tokens
                .checked_sub(baseline.cache_write_input_tokens),
            self.output_tokens.checked_sub(baseline.output_tokens),
        ) else {
            return Err(format!(
                "agent {agent} token counts (input={}, cached_input={}, cache_write_input={}, output={}) are below its prior checkpoint (input={}, cached_input={}, cache_write_input={}, output={}); restore agents/{agent}/{AGENT_JOURNAL_FILE_NAME} or fix {JOURNAL_FILE_NAME}",
                self.input_tokens,
                self.cached_input_tokens,
                self.cache_write_input_tokens,
                self.output_tokens,
                baseline.input_tokens,
                baseline.cached_input_tokens,
                baseline.cache_write_input_tokens,
                baseline.output_tokens,
            ));
        };
        if cached
            .checked_add(cache_write)
            .is_none_or(|sum| sum > input)
        {
            return Err(format!(
                "agent {agent} token delta has cached_input_tokens ({cached}) + cache_write_input_tokens ({cache_write}) above input_tokens ({input}); restore agents/{agent}/{AGENT_JOURNAL_FILE_NAME} or fix {JOURNAL_FILE_NAME}"
            ));
        }
        let delta = TokenCounts {
            input_tokens: input,
            cached_input_tokens: cached,
            cache_write_input_tokens: cache_write,
            output_tokens: output,
        };
        assert!(
            delta.cached_input_tokens + delta.cache_write_input_tokens <= delta.input_tokens,
            "validated token delta has cached_input_tokens + cache_write_input_tokens <= input_tokens"
        );
        Ok(delta)
    }

    pub fn dollars(self, prices: &Prices) -> Result<f64, String> {
        assert!(
            self.cached_input_tokens
                .checked_add(self.cache_write_input_tokens)
                .is_some_and(|sum| sum <= self.input_tokens),
            "cached_input_tokens + cache_write_input_tokens cannot exceed input_tokens"
        );
        let cache_write_price = prices.cache_write.unwrap_or(prices.input);
        assert!(
            prices.input.is_finite()
                && prices.input >= 0.0
                && prices.cached_input.is_finite()
                && prices.cached_input >= 0.0
                && cache_write_price.is_finite()
                && cache_write_price >= 0.0
                && prices.output.is_finite()
                && prices.output >= 0.0,
            "prices must be finite and non-negative"
        );
        let uncached = self.input_tokens - self.cached_input_tokens - self.cache_write_input_tokens;
        let dollars = (uncached as f64 * prices.input
            + self.cached_input_tokens as f64 * prices.cached_input
            + self.cache_write_input_tokens as f64 * cache_write_price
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
    if let Some(cache_write) = prices.cache_write
        && (!cache_write.is_finite() || cache_write < 0.0)
    {
        return Err(format!(
            "{context} has invalid prices.cache_write ({cache_write}); prices must be finite and non-negative"
        ));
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
                        "{context} starts a fresh session with non-zero token counts (input={}, cached_input={}, cache_write_input={}, output={})",
                        epoch.tokens.input_tokens,
                        epoch.tokens.cached_input_tokens,
                        epoch.tokens.cache_write_input_tokens,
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

pub fn agent_spend_state<E: AsRef<RunEvent>>(
    run: &Path,
    events: &[E],
    agent: u32,
) -> Result<AgentSpendState, String> {
    assert!(agent >= 1, "agent numbers start at 1");
    let mut state = AgentSpendState::default();
    for item in events {
        let event = item.as_ref();
        match event {
            RunEvent::Start { agent_epochs, .. } => {
                let mut seen_agents = HashSet::with_capacity(agent_epochs.len());
                let mut matched: Option<&AgentEpoch> = None;
                for epoch in agent_epochs {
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
            }
            RunEvent::AgentReplaced {
                agent: ev_agent,
                dollars,
                new_epoch,
                ..
            } if *ev_agent == agent => {
                let event_name = event.event_name();
                if !dollars.is_finite() || *dollars < 0.0 {
                    return Err(format!(
                        "{} has a {event_name} event for agent {agent} with invalid dollars {dollars}",
                        run.join(JOURNAL_FILE_NAME).display()
                    ));
                }
                state.replaced_dollars = add_finite_dollars(
                    state.replaced_dollars,
                    *dollars,
                    &format!("agent {agent} replaced spend"),
                )?;
                state.prior_session_dollars = 0.0;
                state.active_epoch = None;
                if let Some(epoch) = new_epoch {
                    if epoch.agent != agent {
                        return Err(format!(
                            "{} has a {event_name} event for agent {agent} with mismatched new_epoch agent {}",
                            run.join(JOURNAL_FILE_NAME).display(),
                            epoch.agent
                        ));
                    }
                    state.apply_start_epoch(epoch)?;
                }
            }
            RunEvent::LegReset {
                agent: ev_agent,
                dollars,
                new_epoch,
                ..
            } if *ev_agent == agent => {
                let event_name = event.event_name();
                if !dollars.is_finite() || *dollars < 0.0 {
                    return Err(format!(
                        "{} has a {event_name} event for agent {agent} with invalid dollars {dollars}",
                        run.join(JOURNAL_FILE_NAME).display()
                    ));
                }
                state.replaced_dollars = add_finite_dollars(
                    state.replaced_dollars,
                    *dollars,
                    &format!("agent {agent} replaced spend"),
                )?;
                state.prior_session_dollars = 0.0;
                state.active_epoch = None;
                if new_epoch.agent != agent {
                    return Err(format!(
                        "{} has a {event_name} event for agent {agent} with mismatched new_epoch agent {}",
                        run.join(JOURNAL_FILE_NAME).display(),
                        new_epoch.agent
                    ));
                }
                state.apply_start_epoch(new_epoch)?;
            }
            RunEvent::AgentModified {
                agent: ev_agent,
                agent_epoch: Some(epoch),
                ..
            } if *ev_agent == agent => {
                if epoch.agent != agent {
                    return Err(format!(
                        "{} has an agent_modified event for agent {agent} with mismatched agent_epoch agent {}",
                        run.join(JOURNAL_FILE_NAME).display(),
                        epoch.agent
                    ));
                }
                state.apply_start_epoch(epoch)?;
            }
            _ => {}
        }
    }
    Ok(state)
}

pub fn referee_spend_total<E: AsRef<RunEvent>>(run: &Path, events: &[E]) -> Result<f64, String> {
    let mut total = 0.0_f64;
    for item in events {
        let event = item.as_ref();
        if let RunEvent::RefereeCheck {
            referee_spend_dollars: dollars,
            ..
        } = *event
        {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a {} event with invalid referee_spend_dollars {dollars}",
                    run.join(JOURNAL_FILE_NAME).display(),
                    event.event_name()
                ));
            }
            total = add_finite_dollars(total, dollars, "referee spend")?;
        }
    }
    Ok(total)
}

pub fn judge_spend_dollars<E: AsRef<RunEvent>>(
    run: &Path,
    judge_prices: Option<&Prices>,
    events: &[E],
) -> Result<f64, String> {
    let mut settled_total = 0.0_f64;
    for item in events {
        if let RunEvent::Result {
            judge_spend_dollars: Some(dollars),
            ..
        } = *item.as_ref()
        {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a result event with invalid judge_spend_dollars {dollars}",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            settled_total = add_finite_dollars(settled_total, dollars, "judge spend")?;
        }
    }
    let usage_path = run
        .join(PROXY_USAGE_DIRECTORY_NAME)
        .join(JUDGE_USAGE_FILE_NAME);
    if let Some(snapshot) = read_proxy_usage_snapshot(&usage_path)? {
        let live_dollars = match judge_prices {
            Some(prices) => snapshot.spent_dollars(prices)?,
            None => snapshot.settled_dollars,
        };
        return Ok(settled_total.max(live_dollars));
    }
    Ok(settled_total)
}

fn derive_proxy_usage_path(journal_path: &Path) -> Option<PathBuf> {
    if journal_path.file_name()?.to_str()? != AGENT_JOURNAL_FILE_NAME {
        return None;
    }
    let agent_dir = journal_path.parent()?;
    let agent_str = agent_dir.file_name()?.to_str()?;
    let agent_num: u32 = agent_str.parse().ok()?;
    if agent_num == 0 {
        return None;
    }
    let agents_dir = agent_dir.parent()?;
    if agents_dir.file_name()?.to_str()? != AGENTS_DIRECTORY_NAME {
        return None;
    }
    let run_dir = agents_dir.parent()?;
    Some(
        run_dir
            .join(PROXY_USAGE_DIRECTORY_NAME)
            .join(format!("{agent_num}.json")),
    )
}

pub(crate) fn read_proxy_usage_snapshot(path: &Path) -> Result<Option<ProxyUsageSnapshot>, String> {
    let Some(bytes) = read_optional_regular_nofollow(path, PROXY_USAGE_BYTES_MAX)? else {
        return Ok(None);
    };
    let snapshot: ProxyUsageSnapshot = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not valid proxy usage JSON: {error}", path.display()))?;
    let context = format!("proxy usage {}", path.display());
    snapshot.tokens.validate(&context)?;
    snapshot
        .priced_tokens
        .validate(&format!("{context} priced_tokens"))?;
    if !snapshot.settled_dollars.is_finite() || snapshot.settled_dollars < 0.0 {
        return Err(format!(
            "{} has invalid settled_dollars ({}); spend must be finite and non-negative",
            path.display(),
            snapshot.settled_dollars
        ));
    }
    if snapshot.priced_tokens.input_tokens > snapshot.tokens.input_tokens
        || snapshot.priced_tokens.cached_input_tokens > snapshot.tokens.cached_input_tokens
        || snapshot.priced_tokens.cache_write_input_tokens
            > snapshot.tokens.cache_write_input_tokens
        || snapshot.priced_tokens.output_tokens > snapshot.tokens.output_tokens
    {
        return Err(format!(
            "{} has priced_tokens exceeding cumulative token counts",
            path.display()
        ));
    }
    Ok(Some(snapshot))
}

pub struct AgentJournal {
    path: PathBuf,
    proxy_usage_path: Option<PathBuf>,
    offset: u64,
    min_end_offset: u64,
    oversized_line_start: Option<u64>,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    peak_context_tokens: u64,
    pub last_at: Option<u64>,
    pub tool_calls: u64,
    pub last_event: Option<String>,
    last_end_reason: Option<EndReason>,
    last_end_fatal: bool,
}

impl AgentJournal {
    pub fn new(path: PathBuf) -> Self {
        let proxy_usage_path = derive_proxy_usage_path(&path);
        Self {
            path,
            proxy_usage_path,
            offset: 0,
            min_end_offset: 0,
            oversized_line_start: None,
            input_tokens: 0,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 0,
            peak_context_tokens: 0,
            last_at: None,
            tool_calls: 0,
            last_event: None,
            last_end_reason: None,
            last_end_fatal: false,
        }
    }

    fn sync_proxy_usage(&mut self) -> Result<(), String> {
        let Some(path) = self.proxy_usage_path.as_deref() else {
            return Ok(());
        };
        if let Some(snapshot) = read_proxy_usage_snapshot(path)? {
            self.input_tokens = snapshot.tokens.input_tokens;
            self.cached_input_tokens = snapshot.tokens.cached_input_tokens;
            self.cache_write_input_tokens = snapshot.tokens.cache_write_input_tokens;
            self.output_tokens = snapshot.tokens.output_tokens;
            self.peak_context_tokens = snapshot.peak_context_tokens;
        }
        Ok(())
    }

    pub fn peak_context_tokens(&self) -> u64 {
        self.peak_context_tokens
    }

    pub fn tokens(&self) -> TokenCounts {
        TokenCounts {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            cache_write_input_tokens: self.cache_write_input_tokens,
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
        let len = agent_journal_len_nofollow(&self.path)?;
        self.min_end_offset = self.offset.max(len);
        Ok(())
    }

    pub fn ended_rejected(&self) -> bool {
        self.last_end_reason == Some(EndReason::Rejected)
    }

    pub fn ended_fatal(&self) -> bool {
        self.last_end_reason == Some(EndReason::Failed) && self.last_end_fatal
    }

    pub fn read_for_replace(&mut self) -> Result<(), String> {
        self.sync_proxy_usage()?;
        let _ = self.read_journal_only();
        Ok(())
    }

    pub fn read_for_status(&mut self) -> Result<Option<String>, String> {
        self.sync_proxy_usage()?;
        match self.read_journal_only() {
            Ok(_) => Ok(None),
            Err(error) => {
                self.clear_last_end();
                Ok(Some(error))
            }
        }
    }

    pub fn read(&mut self) -> Result<Vec<String>, String> {
        self.sync_proxy_usage()?;
        self.read_journal_only()
    }

    fn read_journal_only(&mut self) -> Result<Vec<String>, String> {
        let Some((mut file, len)) = open_agent_journal_nofollow(&self.path)? else {
            self.clear_last_end();
            return Ok(Vec::new());
        };
        if len < self.offset {
            self.clear_last_end();
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|error| format!("cannot read {}: {error}", self.path.display()))?;
        let mut rejected = Vec::new();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut line_start = self.offset;
        let mut bytes_scanned: u64 = 0;
        let mut chunk = [0_u8; 65_536];
        loop {
            if bytes_scanned >= AGENT_JOURNAL_READ_BYTES_MAX {
                break;
            }
            let max_chunk = usize::try_from(
                (AGENT_JOURNAL_READ_BYTES_MAX - bytes_scanned).min(chunk.len() as u64),
            )
            .unwrap_or(chunk.len());
            let count = match file.read(&mut chunk[..max_chunk]) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(format!("cannot read {}: {error}", self.path.display()));
                }
            };
            bytes_scanned += count as u64;
            let mut slice = &chunk[..count];
            while !slice.is_empty() {
                if self.oversized_line_start.is_some() {
                    if let Some(nl_pos) = slice.iter().position(|byte| *byte == b'\n') {
                        let line_end = self.offset + nl_pos as u64;
                        self.offset = line_end + 1;
                        self.oversized_line_start = None;
                        self.clear_last_end();
                        line_start = self.offset;
                        slice = &slice[nl_pos + 1..];
                    } else {
                        self.offset += slice.len() as u64;
                        self.clear_last_end();
                        break;
                    }
                    continue;
                }

                if let Some(nl_pos) = slice.iter().position(|byte| *byte == b'\n') {
                    let part = &slice[..nl_pos];
                    let consumed_len = line_buf.len() as u64 + part.len() as u64;
                    if line_buf.len().saturating_add(part.len()) > AGENT_JOURNAL_LINE_BYTES_MAX {
                        line_buf.clear();
                        self.clear_last_end();
                        if rejected.len() < AGENT_JOURNAL_REJECTED_PER_READ_MAX {
                            rejected.push(format!(
                                "line at byte {line_start} ({consumed_len} bytes): journal line exceeds the {AGENT_JOURNAL_LINE_BYTES_MAX}-byte line limit"
                            ));
                        }
                    } else {
                        let full_line: &[u8] = if line_buf.is_empty() {
                            part
                        } else {
                            line_buf.extend_from_slice(part);
                            line_buf.as_slice()
                        };
                        let allow_end = line_start >= self.min_end_offset;
                        if let Err(error) = self.line(full_line, allow_end) {
                            self.clear_last_end();
                            if rejected.len() < AGENT_JOURNAL_REJECTED_PER_READ_MAX {
                                rejected.push(format!(
                                    "line at byte {line_start} ({} bytes): {error}",
                                    full_line.len()
                                ));
                            }
                        }
                        line_buf.clear();
                    }
                    line_start += consumed_len + 1;
                    if self.offset < line_start {
                        self.offset = line_start;
                    }
                    slice = &slice[nl_pos + 1..];
                } else {
                    if line_buf.len().saturating_add(slice.len()) > AGENT_JOURNAL_LINE_BYTES_MAX {
                        self.oversized_line_start = Some(line_start);
                        let partial_len = line_buf.len() as u64 + slice.len() as u64;
                        self.offset = line_start + partial_len;
                        line_buf.clear();
                        self.clear_last_end();
                        if rejected.len() < AGENT_JOURNAL_REJECTED_PER_READ_MAX {
                            rejected.push(format!(
                                "line at byte {line_start} (>= {partial_len} bytes): journal line exceeds the {AGENT_JOURNAL_LINE_BYTES_MAX}-byte line limit"
                            ));
                        }
                    } else {
                        line_buf.extend_from_slice(slice);
                    }
                    break;
                }
            }
        }
        if !line_buf.is_empty() || self.oversized_line_start.is_some() {
            self.clear_last_end();
        }
        self.sync_proxy_usage()?;
        Ok(rejected)
    }

    fn line(&mut self, line: &[u8], allow_end: bool) -> Result<(), String> {
        let record: AgentJournalRecord = serde_json::from_slice(line).map_err(|error| {
            let kind = match error.classify() {
                serde_json::error::Category::Syntax => "invalid JSON syntax",
                serde_json::error::Category::Data => "invalid journal event schema",
                serde_json::error::Category::Eof => "unexpected end of JSON",
                serde_json::error::Category::Io => "I/O error",
            };
            format!(
                "a journal line is not a JSON event ({kind} at column {})",
                error.column()
            )
        })?;
        match &record.event {
            JournalEvent::Model {
                input_tokens,
                cached_input_tokens,
                cache_write_input_tokens,
                output_tokens,
                ..
            } => {
                let (input, cached, cache_write, output) = (
                    *input_tokens,
                    *cached_input_tokens,
                    *cache_write_input_tokens,
                    *output_tokens,
                );
                if cached
                    .checked_add(cache_write)
                    .is_none_or(|sum| sum > input)
                {
                    return Err(
                        "a model event has cached + cache_write input tokens above input tokens"
                            .to_owned(),
                    );
                }
                let (
                    Some(next_input),
                    Some(next_cached),
                    Some(next_cache_write),
                    Some(next_output),
                ) = (
                    self.input_tokens.checked_add(input),
                    self.cached_input_tokens.checked_add(cached),
                    self.cache_write_input_tokens.checked_add(cache_write),
                    self.output_tokens.checked_add(output),
                )
                else {
                    return Err("a model event overflows token counts".to_owned());
                };
                assert!(
                    next_cached + next_cache_write <= next_input,
                    "checked model token totals preserve cached + cache_write <= input_tokens"
                );
                self.input_tokens = next_input;
                self.cached_input_tokens = next_cached;
                self.cache_write_input_tokens = next_cache_write;
                self.output_tokens = next_output;
                let context_tokens = input.saturating_add(output);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_usage_snapshot_preserves_historical_spend_across_price_changes() {
        let part1_prices = Prices {
            input: 2.0,
            cached_input: 0.2,
            cache_write: None,
            output: 4.0,
        };
        let part2_prices = Prices {
            input: 8.0,
            cached_input: 0.8,
            cache_write: None,
            output: 16.0,
        };
        let part1_tokens = TokenCounts {
            input_tokens: 1_000_000,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 0,
        };
        let Ok(settled) = part1_tokens.dollars(&part1_prices) else {
            panic!("part1 dollars");
        };
        let snapshot = ProxyUsageSnapshot {
            tokens: part1_tokens,
            peak_context_tokens: 1_000_000,
            settled_dollars: settled,
            priced_tokens: part1_tokens,
        };
        let Ok(part2_before_new) = snapshot.spent_dollars(&part2_prices) else {
            panic!("part2 before new tokens");
        };
        assert!((part2_before_new - 2.0).abs() < 1e-12);

        let with_new_unpriced = ProxyUsageSnapshot {
            tokens: TokenCounts {
                input_tokens: 1_500_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 0,
            },
            ..snapshot
        };
        let Ok(part2_after_new) = with_new_unpriced.spent_dollars(&part2_prices) else {
            panic!("part2 after new tokens");
        };
        assert!((part2_after_new - 6.0).abs() < 1e-12);

        let Ok(legacy) = serde_json::from_str::<ProxyUsageSnapshot>(
            r#"{"input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}"#,
        ) else {
            panic!("parse legacy snapshot");
        };
        let Ok(legacy_spent) = legacy.spent_dollars(&part2_prices) else {
            panic!("legacy spent");
        };
        assert!((legacy_spent - 4.0).abs() < 1e-12);
    }
}
