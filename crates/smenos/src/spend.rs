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
        let unpriced = self
            .tokens
            .checked_delta_from(self.priced_tokens, "proxy usage snapshot")?;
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

    pub fn checked_delta_from(
        self,
        baseline: TokenCounts,
        context: &str,
    ) -> Result<TokenCounts, String> {
        self.validate(context)?;
        baseline.validate(&format!("{context} priced_tokens"))?;
        let (Some(input), Some(cached), Some(cache_write), Some(output)) = (
            self.input_tokens.checked_sub(baseline.input_tokens),
            self.cached_input_tokens
                .checked_sub(baseline.cached_input_tokens),
            self.cache_write_input_tokens
                .checked_sub(baseline.cache_write_input_tokens),
            self.output_tokens.checked_sub(baseline.output_tokens),
        ) else {
            return Err(format!(
                "{context} has priced_tokens exceeding cumulative token counts"
            ));
        };
        if cached
            .checked_add(cache_write)
            .is_none_or(|sum| sum > input)
        {
            return Err(format!(
                "{context} has unpriced token delta with cached_input_tokens ({cached}) + cache_write_input_tokens ({cache_write}) above input_tokens ({input})"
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
    let _ = snapshot
        .tokens
        .checked_delta_from(snapshot.priced_tokens, &context)?;
    Ok(Some(snapshot))
}

pub struct AgentJournal {
    path: PathBuf,
    proxy_usage_path: Option<PathBuf>,
    offset: u64,
    min_end_offset: u64,
    oversized_line_start: Option<u64>,
    journal_tokens: TokenCounts,
    journal_peak_context_tokens: u64,
    proxy_snapshot: Option<ProxyUsageSnapshot>,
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
            journal_tokens: TokenCounts::default(),
            journal_peak_context_tokens: 0,
            proxy_snapshot: None,
            last_at: None,
            tool_calls: 0,
            last_event: None,
            last_end_reason: None,
            last_end_fatal: false,
        }
    }

    fn sync_proxy_usage(&mut self) -> Result<bool, String> {
        let Some(path) = self.proxy_usage_path.as_deref() else {
            return Ok(false);
        };
        match read_proxy_usage_snapshot(path)? {
            Some(snapshot) => {
                self.proxy_snapshot = Some(snapshot);
                Ok(true)
            }
            None => Ok(self.proxy_snapshot.is_some()),
        }
    }

    pub fn peak_context_tokens(&self) -> u64 {
        match self.proxy_snapshot {
            Some(snapshot) => snapshot.peak_context_tokens,
            None => self.journal_peak_context_tokens,
        }
    }

    pub fn tokens(&self) -> TokenCounts {
        match self.proxy_snapshot {
            Some(snapshot) => snapshot.tokens,
            None => self.journal_tokens,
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

    pub fn read_for_replace(&mut self) -> Result<Option<String>, String> {
        if self.sync_proxy_usage()? {
            return Ok(None);
        }
        match self.read_journal_only() {
            Ok(_) => Ok(None),
            Err(error) => {
                self.clear_last_end();
                Ok(Some(error))
            }
        }
    }

    pub fn read_for_status(&mut self) -> Result<Option<String>, String> {
        let _ = self.sync_proxy_usage()?;
        match self.read_journal_only() {
            Ok(_) => Ok(None),
            Err(error) => {
                self.clear_last_end();
                Ok(Some(error))
            }
        }
    }

    pub fn read(&mut self) -> Result<Vec<String>, String> {
        let _ = self.sync_proxy_usage()?;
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
        let mut limit_reached = false;
        let mut chunk = [0_u8; 65_536];
        loop {
            if bytes_scanned >= AGENT_JOURNAL_READ_BYTES_MAX {
                let mut probe = [0_u8; 1];
                loop {
                    match file.read(&mut probe) {
                        Ok(0) => break,
                        Ok(_) => {
                            limit_reached = true;
                            break;
                        }
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        Err(error) => {
                            return Err(format!("cannot read {}: {error}", self.path.display()));
                        }
                    }
                }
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
        if !line_buf.is_empty() || self.oversized_line_start.is_some() || limit_reached {
            self.clear_last_end();
        }
        if limit_reached {
            return Err(format!(
                "{} exceeded the {AGENT_JOURNAL_READ_BYTES_MAX}-byte read limit; unread events remain past byte {}",
                self.path.display(),
                self.offset
            ));
        }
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
                    self.journal_tokens.input_tokens.checked_add(input),
                    self.journal_tokens.cached_input_tokens.checked_add(cached),
                    self.journal_tokens
                        .cache_write_input_tokens
                        .checked_add(cache_write),
                    self.journal_tokens.output_tokens.checked_add(output),
                )
                else {
                    return Err("a model event overflows token counts".to_owned());
                };
                assert!(
                    next_cached + next_cache_write <= next_input,
                    "checked model token totals preserve cached + cache_write <= input_tokens"
                );
                self.journal_tokens.input_tokens = next_input;
                self.journal_tokens.cached_input_tokens = next_cached;
                self.journal_tokens.cache_write_input_tokens = next_cache_write;
                self.journal_tokens.output_tokens = next_output;
                let context_tokens = input.saturating_add(output);
                self.journal_peak_context_tokens =
                    self.journal_peak_context_tokens.max(context_tokens);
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
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "smenos-spend-test-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = crate::fs_safe::remove_dir_all_safe(&dir);
        let Ok(()) = crate::config::directory_create(&dir) else {
            panic!("create temp dir");
        };
        dir
    }

    #[test]
    fn proxy_usage_snapshot_rejects_decreasing_uncached_input_delta() {
        let dir = temp_test_dir("uncached-delta");
        let path = dir.join(JUDGE_USAGE_FILE_NAME);
        let snapshot = ProxyUsageSnapshot {
            tokens: TokenCounts {
                input_tokens: 1000,
                cached_input_tokens: 900,
                cache_write_input_tokens: 0,
                output_tokens: 100,
            },
            peak_context_tokens: 1100,
            settled_dollars: 0.1,
            priced_tokens: TokenCounts {
                input_tokens: 950,
                cached_input_tokens: 800,
                cache_write_input_tokens: 0,
                output_tokens: 100,
            },
        };
        let Ok(bytes) = serde_json::to_vec(&snapshot) else {
            panic!("serialize snapshot");
        };
        let Ok(()) = crate::fs_safe::file_write_atomic(&path, &bytes) else {
            panic!("write snapshot");
        };
        let read_res = read_proxy_usage_snapshot(&path);
        assert!(
            read_res.is_err(),
            "expected read_proxy_usage_snapshot to reject decreasing uncached input delta"
        );
        let prices = Prices {
            input: 2.0,
            cached_input: 0.2,
            cache_write: None,
            output: 4.0,
        };
        let spend_res = snapshot.spent_dollars(&prices);
        assert!(
            spend_res.is_err(),
            "expected spent_dollars to reject invalid unpriced delta instead of clamping"
        );
        let _ = crate::fs_safe::remove_dir_all_safe(&dir);
    }

    #[test]
    fn agent_journal_read_keeps_proxy_tokens_authoritative_and_isolated() {
        let dir = temp_test_dir("proxy-isolated");
        let proxy_dir = dir.join(PROXY_USAGE_DIRECTORY_NAME);
        let agent_dir = dir.join(AGENTS_DIRECTORY_NAME).join("1");
        let Ok(()) = crate::config::directory_create(&proxy_dir) else {
            panic!("create proxy dir");
        };
        let Ok(()) = crate::config::directory_create(&agent_dir) else {
            panic!("create agent dir");
        };
        let proxy_snap = ProxyUsageSnapshot {
            tokens: TokenCounts {
                input_tokens: u64::MAX - 10,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 5,
            },
            peak_context_tokens: 999,
            settled_dollars: 0.0,
            priced_tokens: TokenCounts::default(),
        };
        let Ok(proxy_bytes) = serde_json::to_vec(&proxy_snap) else {
            panic!("serialize proxy snap");
        };
        let Ok(()) = crate::fs_safe::file_write_atomic(&proxy_dir.join("1.json"), &proxy_bytes)
        else {
            panic!("write proxy snap");
        };
        let journal_path = agent_dir.join(AGENT_JOURNAL_FILE_NAME);
        let model_line = b"{\"event\":\"model\",\"at\":1,\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":20}\n";
        let Ok(()) = crate::fs_safe::file_write_atomic(&journal_path, model_line) else {
            panic!("write journal");
        };

        let mut journal = AgentJournal::new(journal_path);
        let Ok(rejected) = journal.read() else {
            panic!("journal read should succeed");
        };
        assert!(
            rejected.is_empty(),
            "proxy tokens must not combine with journal tokens to overflow: {rejected:?}"
        );
        assert_eq!(journal.tokens(), proxy_snap.tokens);
        assert_eq!(journal.peak_context_tokens(), 999);

        let mut for_replace = AgentJournal::new(agent_dir.join(AGENT_JOURNAL_FILE_NAME));
        let Ok(replace_warn) = for_replace.read_for_replace() else {
            panic!("read_for_replace should succeed with proxy snapshot");
        };
        assert!(replace_warn.is_none());
        assert_eq!(for_replace.tokens(), proxy_snap.tokens);
        assert_eq!(
            for_replace.tool_calls, 0,
            "read_for_replace must skip journal scan when proxy snapshot exists"
        );
        let _ = crate::fs_safe::remove_dir_all_safe(&dir);
    }

    #[test]
    fn agent_journal_read_surfaces_read_limit_and_resumes_incrementally() {
        let dir = temp_test_dir("read-limit");
        let agent_dir = dir.join(AGENTS_DIRECTORY_NAME).join("1");
        let Ok(()) = crate::config::directory_create(&agent_dir) else {
            panic!("create agent dir");
        };
        let journal_path = agent_dir.join(AGENT_JOURNAL_FILE_NAME);
        let tool_line = b"{\"event\":\"tool\",\"at\":1,\"command\":\"true\",\"exit\":0,\"killed\":false,\"seconds\":0}\n";
        let repeat = (AGENT_JOURNAL_READ_BYTES_MAX as usize / tool_line.len()) + 2;
        let mut payload = Vec::with_capacity(repeat * tool_line.len() + 128);
        for _ in 0..repeat {
            payload.extend_from_slice(tool_line);
        }
        payload.extend_from_slice(
            b"{\"event\":\"end\",\"at\":2,\"reason\":\"rejected\",\"error\":\"late\"}\n",
        );
        let Ok(()) = crate::fs_safe::file_write_atomic(&journal_path, &payload) else {
            panic!("write oversized journal");
        };

        let mut incremental = AgentJournal::new(journal_path.clone());
        let first = incremental.read();
        let Err(limit_err) = first else {
            panic!("expected read() to surface 16 MiB limit error");
        };
        assert!(
            limit_err.contains(&AGENT_JOURNAL_READ_BYTES_MAX.to_string()),
            "{limit_err}"
        );
        assert!(!incremental.ended_rejected());

        let Ok(second_rejected) = incremental.read() else {
            panic!("second incremental read should drain remainder");
        };
        assert!(second_rejected.is_empty());
        assert_eq!(incremental.tool_calls, repeat as u64);
        assert!(incremental.ended_rejected());

        let mut for_status = AgentJournal::new(journal_path.clone());
        let Ok(status_err) = for_status.read_for_status() else {
            panic!("read_for_status should return Ok(Some(err))");
        };
        assert!(
            status_err
                .as_deref()
                .is_some_and(|msg| msg.contains(&AGENT_JOURNAL_READ_BYTES_MAX.to_string())),
            "expected status error on read limit, got {status_err:?}"
        );

        let mut for_replace = AgentJournal::new(journal_path);
        let Ok(replace_warn) = for_replace.read_for_replace() else {
            panic!("read_for_replace should return Ok(Some(warn))");
        };
        assert!(
            replace_warn
                .as_deref()
                .is_some_and(|msg| msg.contains(&AGENT_JOURNAL_READ_BYTES_MAX.to_string())),
            "expected replace warning on read limit without proxy usage, got {replace_warn:?}"
        );

        let exact_path = agent_dir.join("exact.jsonl");
        let unit = b"{\"event\":\"tool\",\"at\":1,\"command\":\"123456789012345678901234567\"}\n";
        assert_eq!(unit.len(), 64);
        let exact_repeat = AGENT_JOURNAL_READ_BYTES_MAX as usize / unit.len();
        let mut exact_payload = Vec::with_capacity(AGENT_JOURNAL_READ_BYTES_MAX as usize);
        for _ in 0..exact_repeat {
            exact_payload.extend_from_slice(unit);
        }
        assert_eq!(exact_payload.len() as u64, AGENT_JOURNAL_READ_BYTES_MAX);
        let Ok(()) = crate::fs_safe::file_write_atomic(&exact_path, &exact_payload) else {
            panic!("write exact-limit journal");
        };
        let mut exact_journal = AgentJournal::new(exact_path);
        let Ok(exact_rejected) = exact_journal.read() else {
            panic!("exact 16 MiB file must not trigger false read limit error");
        };
        assert!(exact_rejected.is_empty());
        assert_eq!(exact_journal.tool_calls, exact_repeat as u64);

        let _ = crate::fs_safe::remove_dir_all_safe(&dir);
    }
}
