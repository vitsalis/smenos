use crate::model::{Reply, Usage, is_zero_u64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static ATOMIC_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

const CONFIG_FILE_NAME: &str = "config.json";
const PROMPT_FILE_NAME: &str = "prompt.md";
const TASK_FILE_NAME: &str = "task.md";
const TRANSCRIPT_FILE_NAME: &str = "transcript.json";
const JOURNAL_FILE_NAME: &str = "journal.jsonl";
const INBOX_DIRECTORY_NAME: &str = "inbox";
const STATE_DIRECTORY_NAME: &str = "state";
const STATE_FILE_NAME: &str = "state/state.json";
const INBOX_CLAIM_FILE_NAME: &str = "state/inbox_claim.json";
const OUTPUT_FILE_NAME: &str = "state/output";
const KEPT_OUTPUTS_DIRECTORY_NAME: &str = "outputs";
const KEPT_TRANSCRIPTS_DIRECTORY_NAME: &str = "transcripts";
const PRIVATE_MODE: u32 = 0o600;
const SESSION_FILE_BYTES_MAX: u64 = 4 * 1024 * 1024;
const TRANSCRIPT_FILE_BYTES_MAX: u64 = 64 * 1024 * 1024;

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
    )
))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64",
    ))
))]
const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4_000;
#[cfg(target_os = "linux")]
const O_CLOEXEC: i32 = 0o2_000_000;
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;
const ROLLBACK_OUTPUT_STUB: &str = "[agent] the model API rejected the request after this command; its output was omitted from the transcript. Files are untouched; inspect selectively or take a different step.";
const NEUTRAL_RESET_NOTE: &str =
    "[agent] The transcript was started again from the task. Files are untouched.";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum Provider {
    #[default]
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::OpenAiResponses => "openai-responses",
            Provider::Anthropic => "anthropic",
            Provider::OpenRouter => "openrouter",
        }
    }

    pub fn default_api_base(self) -> &'static str {
        match self {
            Provider::OpenAiResponses => "https://api.openai.com/v1",
            Provider::Anthropic => "https://api.anthropic.com/v1",
            Provider::OpenRouter => "https://openrouter.ai/api/v1",
        }
    }

    pub fn endpoint_path(self) -> &'static str {
        match self {
            Provider::OpenAiResponses => "/responses",
            Provider::Anthropic => "/messages",
            Provider::OpenRouter => "/chat/completions",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Reply,
    UsageLimit,
    Rejected,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectAction {
    Rollback,
    Reset,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JournalEvent {
    Model {
        #[serde(default)]
        turn: u64,
        input_tokens: u64,
        cached_input_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_write_input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        seconds: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incomplete: Option<Value>,
    },
    Tool {
        command: String,
        #[serde(default)]
        exit: Option<i32>,
        #[serde(default)]
        killed: bool,
        #[serde(default)]
        seconds: f64,
    },
    Retry {
        retry: u64,
        reason: String,
    },
    Overflow {
        context_tokens: u64,
        turn: u64,
        kept: String,
    },
    Rejected {
        action: RejectAction,
        turn: u64,
        kept: String,
        error: String,
    },
    End {
        reason: EndReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fatal: bool,
    },
}

impl JournalEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            JournalEvent::Model { .. } => "model",
            JournalEvent::Tool { .. } => "tool",
            JournalEvent::Retry { .. } => "retry",
            JournalEvent::Overflow { .. } => "overflow",
            JournalEvent::Rejected { .. } => "rejected",
            JournalEvent::End { .. } => "end",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalRecord {
    #[serde(flatten)]
    pub event: JournalEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TraceTurn {
    pub turn: u64,
    pub at: u64,
    pub afresh: bool,
    pub input: Vec<Value>,
    pub output: Vec<Value>,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<Value>,
}

pub enum Stop {
    UsageLimit(String),
    Rejected(String),
    Locked,
    Failed(String),
    Fatal(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Credentials {
    AuthFile(PathBuf),
    ProxySocket(PathBuf),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSessionConfig {
    #[serde(default)]
    provider: Option<Provider>,
    model: String,
    reasoning_effort: String,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    workdir: PathBuf,
    api_base: String,
    #[serde(default)]
    auth_file: Option<PathBuf>,
    #[serde(default)]
    proxy_socket: Option<PathBuf>,
    bash_timeout_seconds: u64,
    bash_timeout_seconds_max: u64,
    bash_output_bytes_max: u64,
    context_window_tokens: u64,
    model_call_seconds_max: u64,
    retries: u64,
    retry_wait_seconds: u64,
    refusals_max: u64,
}

fn is_blank_path(path: &Path) -> bool {
    path.as_os_str().is_empty() || path.to_str().is_some_and(|value| value.trim().is_empty())
}

impl TryFrom<RawSessionConfig> for Config {
    type Error = String;

    fn try_from(raw: RawSessionConfig) -> Result<Self, Self::Error> {
        let credentials = match (raw.auth_file, raw.proxy_socket) {
            (Some(_), Some(_)) => {
                return Err(
                    "auth_file and proxy_socket cannot both be set; omit auth_file when proxy_socket injects credentials on the host"
                        .to_owned(),
                );
            }
            (None, Some(proxy_socket)) => {
                if is_blank_path(&proxy_socket) {
                    return Err(
                        "proxy_socket is blank; give the proxy socket path or omit proxy_socket"
                            .to_owned(),
                    );
                }
                Credentials::ProxySocket(proxy_socket)
            }
            (Some(auth_file), None) => {
                if is_blank_path(&auth_file) {
                    return Err(
                        "auth_file is blank; give the login file path or use proxy_socket"
                            .to_owned(),
                    );
                }
                Credentials::AuthFile(auth_file)
            }
            (None, None) => {
                return Err("auth_file is missing; give auth_file or proxy_socket".to_owned());
            }
        };
        let provider = raw.provider.unwrap_or_default();
        Ok(Self {
            configured_provider: raw.provider,
            provider,
            model: raw.model,
            reasoning_effort: raw.reasoning_effort,
            max_output_tokens: raw.max_output_tokens,
            workdir: raw.workdir,
            api_base: raw.api_base,
            credentials,
            bash_timeout_seconds: raw.bash_timeout_seconds,
            bash_timeout_seconds_max: raw.bash_timeout_seconds_max,
            bash_output_bytes_max: raw.bash_output_bytes_max,
            context_window_tokens: raw.context_window_tokens,
            model_call_seconds_max: raw.model_call_seconds_max,
            retries: raw.retries,
            retry_wait_seconds: raw.retry_wait_seconds,
            refusals_max: raw.refusals_max,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawSessionConfig")]
pub struct Config {
    #[serde(rename = "provider", skip_serializing_if = "Option::is_none")]
    pub configured_provider: Option<Provider>,
    #[serde(skip)]
    pub provider: Provider,
    pub model: String,
    pub reasoning_effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    pub workdir: PathBuf,
    pub api_base: String,
    #[serde(flatten)]
    pub credentials: Credentials,
    pub bash_timeout_seconds: u64,
    pub bash_timeout_seconds_max: u64,
    pub bash_output_bytes_max: u64,
    pub context_window_tokens: u64,
    pub model_call_seconds_max: u64,
    pub retries: u64,
    pub retry_wait_seconds: u64,
    pub refusals_max: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptPhase {
    Fresh,
    RolledBack,
    Active { last_accepted_len: usize },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    provider: Provider,
    session_id: String,
    turns: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    cache_write_input_tokens: u64,
    output_tokens: u64,
    seconds: u64,
    phase: TranscriptPhase,
}

#[derive(Deserialize)]
struct Transcript {
    items: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxClaimEntry {
    name: String,
    sha256: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxClaim {
    committed_items_len: usize,
    entries: Vec<InboxClaimEntry>,
}

pub struct Session {
    pub config: Config,
    pub prompt: String,
    directory: PathBuf,
    _lock: File,
    journal: File,
    state: State,
    seconds_before: u64,
    started: Instant,
    items: Vec<Value>,
    traced: Option<Vec<Value>>,
}

pub fn user_message(provider: Provider, text: &str) -> Value {
    match provider {
        Provider::OpenAiResponses => json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }],
        }),
        Provider::Anthropic => json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        }),
        Provider::OpenRouter => json!({
            "role": "user",
            "content": text,
        }),
    }
}

pub fn tool_output_message(provider: Provider, call_id: &str, output: &str) -> Value {
    match provider {
        Provider::OpenAiResponses => json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": output,
        }),
        Provider::Anthropic => json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": call_id,
                "content": output,
            }],
        }),
        Provider::OpenRouter => json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": output,
        }),
    }
}

pub fn file_write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (temporary, mut file) = loop {
        let seq = ATOMIC_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".smenos-tmp-{pid}-{seq}"));
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true).mode(PRIVATE_MODE);
        #[cfg(target_os = "linux")]
        opts.custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("cannot write {}: {error}", path.display())),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let committed = written.and_then(|()| std::fs::rename(&temporary, path));
    if let Err(error) = committed {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn validate_inbox_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name
            .chars()
            .any(|ch| ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}')
    {
        return Err(format!(
            "inbox claim entry name {name:?} is empty or contains control characters"
        ));
    }
    let mut components = Path::new(name).components();
    if name.contains('/')
        || !matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        )
    {
        return Err(format!(
            "inbox claim entry name {name:?} must be a single file name without directory separators"
        ));
    }
    Ok(())
}

pub fn unix_seconds() -> u64 {
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    since.as_secs()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open_regular_nofollow_for_read(path: &Path) -> Result<Option<File>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(target_os = "linux")]
        Err(error) if error.raw_os_error() == Some(ELOOP) => {
            return Err(format!(
                "{} is a symlink, not a regular file",
                path.display()
            ));
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(Some(file))
}

fn file_read_optional_capped(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = open_regular_nofollow_for_read(path)? else {
        return Ok(None);
    };
    let len = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
        .len();
    if len > limit {
        return Err(format!(
            "{} exceeds the {limit}-byte limit ({len} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds the {limit}-byte limit", path.display()));
    }
    Ok(Some(bytes))
}

fn file_read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    match file_read_optional_capped(path, limit)? {
        Some(bytes) => Ok(bytes),
        None => Err(format!(
            "cannot read {}: No such file or directory",
            path.display()
        )),
    }
}

fn file_read(path: &Path) -> Result<Vec<u8>, String> {
    file_read_capped(path, SESSION_FILE_BYTES_MAX)
}

fn text_read(path: &Path) -> Result<String, String> {
    String::from_utf8(file_read(path)?).map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

fn transcript_parse(bytes: &[u8]) -> Result<Vec<Value>, String> {
    serde_json::from_slice::<Transcript>(bytes)
        .map(|transcript| transcript.items)
        .map_err(|error| format!("it is not {{\"items\":[...]}}: {error}"))
}

fn journal_open(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).append(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    let mut journal = opts.open(path)?;
    let meta = journal.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > 0 {
        let mut last = [0];
        journal.seek(SeekFrom::End(-1))?;
        journal.read_exact(&mut last)?;
        if last != *b"\n" {
            journal.write_all(b"\n")?;
        }
    }
    Ok(journal)
}

fn anthropic_block_ids<'a>(
    item: &'a Value,
    role: &str,
    block_type: &str,
    id_key: &str,
) -> Vec<&'a str> {
    if item["role"] != role {
        return Vec::new();
    }
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == block_type)
        .filter_map(|block| block[id_key].as_str())
        .collect()
}

fn openrouter_tool_call_ids(item: &Value) -> Vec<&str> {
    if item["role"] != "assistant" {
        return Vec::new();
    }
    item["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|call| call["id"].as_str())
        .collect()
}

fn unanswered_call_ids(provider: Provider, items: &[Value]) -> Vec<String> {
    let mut pending: Vec<String> = Vec::new();
    let mark_answered = |pending: &mut Vec<String>, call_id: &str| {
        if let Some(position) = pending.iter().position(|id| id == call_id) {
            pending.remove(position);
        }
    };
    match provider {
        Provider::OpenAiResponses => {
            for item in items {
                match item["type"].as_str() {
                    Some("function_call") => {
                        if let Some(call_id) = item["call_id"].as_str() {
                            pending.push(call_id.to_owned());
                        }
                    }
                    Some("function_call_output") => {
                        if let Some(call_id) = item["call_id"].as_str() {
                            mark_answered(&mut pending, call_id);
                        }
                    }
                    _ => {}
                }
            }
        }
        Provider::Anthropic => {
            for item in items {
                for call_id in anthropic_block_ids(item, "assistant", "tool_use", "id") {
                    pending.push(call_id.to_owned());
                }
                for call_id in anthropic_block_ids(item, "user", "tool_result", "tool_use_id") {
                    mark_answered(&mut pending, call_id);
                }
            }
        }
        Provider::OpenRouter => {
            for item in items {
                for call_id in openrouter_tool_call_ids(item) {
                    pending.push(call_id.to_owned());
                }
                if item["role"] == "tool"
                    && let Some(call_id) = item["tool_call_id"].as_str()
                {
                    mark_answered(&mut pending, call_id);
                }
            }
        }
    }
    pending
}

fn has_tool_output(provider: Provider, items: &[Value]) -> bool {
    match provider {
        Provider::OpenAiResponses => items
            .iter()
            .any(|item| item["type"] == "function_call_output"),
        Provider::Anthropic => items.iter().any(|item| {
            item["role"] == "user"
                && item["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
        }),
        Provider::OpenRouter => items.iter().any(|item| item["role"] == "tool"),
    }
}

fn stub_tool_outputs(provider: Provider, items: &mut [Value]) -> usize {
    let mut replaced = 0;
    match provider {
        Provider::OpenAiResponses => {
            for item in items {
                if item["type"] == "function_call_output"
                    && let Some(fields) = item.as_object_mut()
                {
                    fields.insert(
                        "output".to_owned(),
                        Value::String(ROLLBACK_OUTPUT_STUB.to_owned()),
                    );
                    replaced += 1;
                }
            }
        }
        Provider::Anthropic => {
            for item in items {
                if item["role"] == "user"
                    && let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut)
                {
                    for block in blocks {
                        if block["type"] == "tool_result"
                            && let Some(fields) = block.as_object_mut()
                        {
                            fields.insert(
                                "content".to_owned(),
                                Value::String(ROLLBACK_OUTPUT_STUB.to_owned()),
                            );
                            replaced += 1;
                        }
                    }
                }
            }
        }
        Provider::OpenRouter => {
            for item in items {
                if item["role"] == "tool"
                    && let Some(fields) = item.as_object_mut()
                {
                    fields.insert(
                        "content".to_owned(),
                        Value::String(ROLLBACK_OUTPUT_STUB.to_owned()),
                    );
                    replaced += 1;
                }
            }
        }
    }
    replaced
}

fn transcript_bytes(items: &[Value]) -> Vec<u8> {
    let lines: Vec<String> = items.iter().map(Value::to_string).collect();
    format!("{{\"items\":[\n{}\n]}}\n", lines.join(",\n")).into_bytes()
}

impl Session {
    pub fn open(directory: &Path) -> Result<Self, Stop> {
        let lock = File::open(directory).map_err(|error| {
            Stop::Failed(format!(
                "cannot open the session directory {}: {error}",
                directory.display()
            ))
        })?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Stop::Locked),
            Err(TryLockError::Error(error)) => {
                return Err(Stop::Failed(format!(
                    "cannot lock {}: {error}",
                    directory.display()
                )));
            }
        }
        Self::load(directory, lock).map_err(Stop::Failed)
    }

    fn load(directory: &Path, lock: File) -> Result<Self, String> {
        let directory = directory
            .canonicalize()
            .map_err(|error| format!("cannot resolve {}: {error}", directory.display()))?;
        for name in [
            INBOX_DIRECTORY_NAME,
            STATE_DIRECTORY_NAME,
            KEPT_OUTPUTS_DIRECTORY_NAME,
            KEPT_TRANSCRIPTS_DIRECTORY_NAME,
        ] {
            let path = directory.join(name);
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        }
        let config_path = directory.join(CONFIG_FILE_NAME);
        let mut config: Config =
            serde_json::from_slice(&file_read(&config_path)?).map_err(|error| {
                format!(
                    "{} is not a valid configuration: {error}",
                    config_path.display()
                )
            })?;
        if config.api_base.trim().is_empty() {
            return Err("api_base is blank; give the model API base URL".to_owned());
        }
        crate::auth::validate_base_url(&config.api_base)
            .map_err(|error| format!("api_base is not a valid URL: {error}"))?;
        if config.max_output_tokens == Some(0) {
            return Err("max_output_tokens is 0; give tokens above zero".to_owned());
        }
        if config.provider == Provider::Anthropic && config.max_output_tokens.is_none() {
            return Err(
                "max_output_tokens is required for provider \"anthropic\"; give a positive integer"
                    .to_owned(),
            );
        }
        if config.bash_timeout_seconds == 0 {
            return Err("bash_timeout_seconds is 0; give seconds above zero".to_owned());
        }
        if config.bash_timeout_seconds_max < config.bash_timeout_seconds {
            return Err(format!(
                "bash_timeout_seconds_max is {}, below bash_timeout_seconds ({}); give at least {}",
                config.bash_timeout_seconds_max,
                config.bash_timeout_seconds,
                config.bash_timeout_seconds
            ));
        }
        config.workdir = directory.join(&config.workdir);
        match &mut config.credentials {
            Credentials::AuthFile(path) | Credentials::ProxySocket(path) => {
                *path = directory.join(&*path);
            }
        }
        let prompt = text_read(&directory.join(PROMPT_FILE_NAME))?;
        let journal_path = directory.join(JOURNAL_FILE_NAME);
        let journal = journal_open(&journal_path)
            .map_err(|error| format!("cannot open {}: {error}", journal_path.display()))?;
        let state_path = directory.join(STATE_FILE_NAME);
        let transcript_path = directory.join(TRANSCRIPT_FILE_NAME);
        let state_bytes = file_read_optional_capped(&state_path, SESSION_FILE_BYTES_MAX)?;
        let known = state_bytes.is_some();
        let state: State = match state_bytes {
            Some(bytes) => {
                let state: State = serde_json::from_slice(&bytes).map_err(|error| {
                    format!("{} is not a valid state: {error}", state_path.display())
                })?;
                if state.provider != config.provider {
                    return Err(format!(
                        "this session ran with provider \"{}\" and config.json sets \"{}\"; keep the same provider or start a fresh session",
                        state.provider.as_str(),
                        config.provider.as_str()
                    ));
                }
                state
            }
            None => {
                let seed = format!(
                    "{} {} {:?}",
                    directory.display(),
                    std::process::id(),
                    SystemTime::now()
                );
                State {
                    provider: config.provider,
                    session_id: sha256_hex(seed.as_bytes()),
                    turns: 0,
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    seconds: 0,
                    phase: TranscriptPhase::Fresh,
                }
            }
        };
        let items = if known {
            transcript_parse(&file_read_capped(
                &transcript_path,
                TRANSCRIPT_FILE_BYTES_MAX,
            )?)
            .map_err(|error| format!("cannot use {}: {error}", transcript_path.display()))?
        } else {
            match file_read_optional_capped(&transcript_path, TRANSCRIPT_FILE_BYTES_MAX)? {
                Some(bytes) => transcript_parse(&bytes).map_err(|error| {
                    format!("cannot use {}: {error}", transcript_path.display())
                })?,
                None => vec![user_message(
                    config.provider,
                    &text_read(&directory.join(TASK_FILE_NAME))?,
                )],
            }
        };
        if let TranscriptPhase::Active { last_accepted_len } = state.phase
            && last_accepted_len > items.len()
        {
            return Err(format!(
                "{} is inconsistent with {}: phase last_accepted_len ({last_accepted_len}) exceeds transcript length ({}); repair state files or start a fresh session",
                state_path.display(),
                transcript_path.display(),
                items.len()
            ));
        }
        let mut session = Self {
            config,
            prompt,
            directory,
            _lock: lock,
            journal,
            seconds_before: state.seconds,
            state,
            started: Instant::now(),
            items,
            traced: None,
        };
        if !known {
            session.save()?;
        }
        session.reconcile_inbox_claim()?;
        Ok(session)
    }

    pub fn session_id(&self) -> &str {
        &self.state.session_id
    }

    pub fn is_fresh(&self) -> bool {
        matches!(self.state.phase, TranscriptPhase::Fresh)
    }

    pub fn user_message(&self, text: &str) -> Value {
        user_message(self.config.provider, text)
    }

    pub fn tool_output_message(&self, call_id: &str, output: &str) -> Value {
        tool_output_message(self.config.provider, call_id, output)
    }

    pub fn items(&self) -> &[Value] {
        &self.items
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn output_path(&self) -> PathBuf {
        self.directory.join(OUTPUT_FILE_NAME)
    }

    pub fn kept_output_path(&self, call: usize) -> PathBuf {
        self.directory
            .join(KEPT_OUTPUTS_DIRECTORY_NAME)
            .join(format!("{}-{call}", self.state.turns))
    }

    pub fn file_write(&self, name: &str, bytes: &[u8]) -> Result<(), Stop> {
        file_write_atomic(&self.directory.join(name), bytes).map_err(Stop::Failed)
    }

    pub fn journal(&mut self, event: JournalEvent) -> Result<(), Stop> {
        let record = JournalRecord {
            event,
            at: Some(unix_seconds()),
        };
        let Ok(mut line) = serde_json::to_vec(&record) else {
            unreachable!("journal record serializes");
        };
        line.push(b'\n');
        self.journal
            .write_all(&line)
            .map_err(|error| Stop::Failed(format!("cannot write {JOURNAL_FILE_NAME}: {error}")))
    }

    fn save(&mut self) -> Result<(), String> {
        self.state.seconds = self
            .seconds_before
            .saturating_add(self.started.elapsed().as_secs());
        file_write_atomic(
            &self.directory.join(TRANSCRIPT_FILE_NAME),
            &transcript_bytes(&self.items),
        )?;
        let Ok(state) = serde_json::to_vec(&self.state) else {
            unreachable!("the state serializes");
        };
        file_write_atomic(&self.directory.join(STATE_FILE_NAME), &state)
    }

    pub fn append(&mut self, items: Vec<Value>) -> Result<(), Stop> {
        self.items.extend(items);
        self.save().map_err(Stop::Failed)
    }

    pub fn resume(&mut self) -> Result<(), Stop> {
        let provider = self.config.provider;
        let outputs: Vec<Value> = unanswered_call_ids(provider, &self.items)
            .into_iter()
            .map(|call_id| {
                tool_output_message(
                    provider,
                    &call_id,
                    "[agent] the agent process stopped before this call finished; its output is lost and the command may still be running",
                )
            })
            .collect();
        if outputs.is_empty() {
            return Ok(());
        }
        self.append(outputs)
    }

    fn reconcile_inbox_claim(&mut self) -> Result<(), String> {
        let claim_path = self.directory.join(INBOX_CLAIM_FILE_NAME);
        let Some(claim_bytes) = file_read_optional_capped(&claim_path, SESSION_FILE_BYTES_MAX)?
        else {
            return Ok(());
        };
        let claim: InboxClaim = serde_json::from_slice(&claim_bytes).map_err(|error| {
            format!(
                "{} is not a valid inbox claim: {error}",
                claim_path.display()
            )
        })?;
        for entry in &claim.entries {
            validate_inbox_entry_name(&entry.name).map_err(|error| {
                format!(
                    "{} is not a valid inbox claim: {error}",
                    claim_path.display()
                )
            })?;
        }
        if self.items.len() == claim.committed_items_len {
            let inbox = self.directory.join(INBOX_DIRECTORY_NAME);
            let inbox_meta = std::fs::symlink_metadata(&inbox)
                .map_err(|error| format!("cannot read {}: {error}", inbox.display()))?;
            if !inbox_meta.file_type().is_dir() {
                return Err(format!("{} is not a directory", inbox.display()));
            }
            self.save()?;
            for entry in &claim.entries {
                let path = inbox.join(&entry.name);
                let should_remove = match &entry.sha256 {
                    Some(expected) => {
                        match file_read_optional_capped(&path, SESSION_FILE_BYTES_MAX) {
                            Ok(Some(bytes)) => sha256_hex(&bytes) == *expected,
                            Ok(None) | Err(_) => false,
                        }
                    }
                    None => match std::fs::symlink_metadata(&path) {
                        Ok(meta) => meta.file_type().is_file(),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                        Err(error) => {
                            return Err(format!("cannot inspect {}: {error}", path.display()));
                        }
                    },
                };
                if should_remove {
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(format!("cannot remove {}: {error}", path.display()));
                        }
                    }
                }
            }
        }
        match std::fs::remove_file(&claim_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("cannot remove {}: {error}", claim_path.display())),
        }
    }

    pub fn inbox_deliver(&mut self) -> Result<(), Stop> {
        self.reconcile_inbox_claim().map_err(Stop::Failed)?;
        let inbox = self.directory.join(INBOX_DIRECTORY_NAME);
        let inbox_error = |error: std::io::Error| {
            Stop::Failed(format!("cannot read {}: {error}", inbox.display()))
        };
        let inbox_meta = std::fs::symlink_metadata(&inbox).map_err(inbox_error)?;
        if !inbox_meta.file_type().is_dir() {
            return Err(Stop::Failed(format!(
                "{} is not a directory",
                inbox.display()
            )));
        }
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&inbox).map_err(inbox_error)? {
            let entry = entry.map_err(inbox_error)?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".smenos-tmp-")
            {
                continue;
            }
            if entry.file_type().map_err(inbox_error)?.is_file() {
                paths.push(entry.path());
            }
        }
        paths.sort();
        let mut entries = Vec::with_capacity(paths.len());
        let mut messages = Vec::new();
        for path in &paths {
            let (sha256, text) = match file_read(path) {
                Ok(bytes) => {
                    let digest = sha256_hex(&bytes);
                    let text = match String::from_utf8(bytes) {
                        Ok(text) => text,
                        Err(_) => {
                            format!(
                                "[agent] an inbox file was dropped: {} is not UTF-8 text",
                                path.display()
                            )
                        }
                    };
                    (Some(digest), text)
                }
                Err(error) => (None, format!("[agent] an inbox file was dropped: {error}")),
            };
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                entries.push(InboxClaimEntry {
                    name: name.to_owned(),
                    sha256,
                });
            }
            if self.config.provider == Provider::Anthropic && text.trim().is_empty() {
                continue;
            }
            messages.push(user_message(self.config.provider, &text));
        }
        let claim_path = self.directory.join(INBOX_CLAIM_FILE_NAME);
        if !messages.is_empty() {
            let claim = InboxClaim {
                committed_items_len: self.items.len() + messages.len(),
                entries,
            };
            let Ok(claim_bytes) = serde_json::to_vec(&claim) else {
                unreachable!("inbox claim serializes");
            };
            file_write_atomic(&claim_path, &claim_bytes).map_err(Stop::Failed)?;
            self.append(messages)?;
        }
        for path in &paths {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Stop::Failed(format!(
                        "cannot remove {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        match std::fs::remove_file(&claim_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Stop::Failed(format!(
                    "cannot remove {}: {error}",
                    claim_path.display()
                )));
            }
        }
        Ok(())
    }

    fn trace(&mut self, reply: &Reply) -> Result<(), Stop> {
        let input = self.items().to_vec();
        let continued = self
            .traced
            .as_ref()
            .filter(|traced| input.starts_with(traced))
            .map_or(0, Vec::len);
        let turn = TraceTurn {
            turn: self.state.turns,
            at: unix_seconds(),
            afresh: continued == 0,
            input: input[continued..].to_vec(),
            output: reply.items.clone(),
            usage: reply.usage,
            incomplete: reply.incomplete.clone(),
        };
        let Ok(mut line) = serde_json::to_vec(&turn) else {
            unreachable!("trace turn serializes");
        };
        line.push(b'\n');
        self.traced = Some(input);
        let mut output = std::io::stdout().lock();
        output
            .write_all(&line)
            .and_then(|()| output.flush())
            .map_err(|error| {
                Stop::Failed(format!(
                    "cannot write the trace to standard output: {error}"
                ))
            })
    }

    pub fn reply_accept(&mut self, reply: &Reply) -> Result<(), Stop> {
        let last_accepted_len = self.items.len();
        self.state.turns = self.state.turns.saturating_add(1);
        self.trace(reply)?;
        self.state.input_tokens = self
            .state
            .input_tokens
            .saturating_add(reply.usage.input_tokens);
        self.state.cached_input_tokens = self
            .state
            .cached_input_tokens
            .saturating_add(reply.usage.cached_input_tokens);
        self.state.cache_write_input_tokens = self
            .state
            .cache_write_input_tokens
            .saturating_add(reply.usage.cache_write_input_tokens);
        self.state.output_tokens = self
            .state
            .output_tokens
            .saturating_add(reply.usage.output_tokens);
        self.journal(JournalEvent::Model {
            turn: self.state.turns,
            input_tokens: reply.usage.input_tokens,
            cached_input_tokens: reply.usage.cached_input_tokens,
            cache_write_input_tokens: reply.usage.cache_write_input_tokens,
            output_tokens: reply.usage.output_tokens,
            seconds: reply.seconds,
            incomplete: reply.incomplete.clone(),
        })?;
        let window = self.config.context_window_tokens;
        if matches!(self.state.phase, TranscriptPhase::Fresh) && reply.usage.input_tokens > window {
            self.save().map_err(Stop::Failed)?;
            return Err(Stop::Failed(format!(
                "the first request of the transcript had {} input tokens, over the window of {window}, and there is nothing to drop: raise context_window_tokens or shorten the task",
                reply.usage.input_tokens
            )));
        }
        self.state.phase = TranscriptPhase::Active { last_accepted_len };
        self.append(reply.items.clone())
    }

    pub fn usage_record(&mut self, usage: Usage, seconds: f64) -> Result<(), Stop> {
        self.state.input_tokens = self.state.input_tokens.saturating_add(usage.input_tokens);
        self.state.cached_input_tokens = self
            .state
            .cached_input_tokens
            .saturating_add(usage.cached_input_tokens);
        self.state.cache_write_input_tokens = self
            .state
            .cache_write_input_tokens
            .saturating_add(usage.cache_write_input_tokens);
        self.state.output_tokens = self.state.output_tokens.saturating_add(usage.output_tokens);
        self.journal(JournalEvent::Model {
            turn: self.state.turns,
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            cache_write_input_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            seconds,
            incomplete: None,
        })?;
        self.save().map_err(Stop::Failed)
    }

    pub fn overflow(&mut self, usage: &Usage) -> Result<(), Stop> {
        let total = u128::from(usage.input_tokens) + u128::from(usage.output_tokens);
        let window = self.config.context_window_tokens;
        if total <= u128::from(window) {
            return Ok(());
        }
        let context = usage.input_tokens.saturating_add(usage.output_tokens);
        self.start_again(
            |path| {
                format!(
                    "[agent] the context was {total} tokens, over the window of {window}: the transcript was started again from the task. The transcript until then is the file {}. Files are untouched.",
                    path.display()
                )
            },
            |turn, kept| JournalEvent::Overflow {
                context_tokens: context,
                turn,
                kept,
            },
        )
    }

    fn keep_transcript(&self) -> Result<String, Stop> {
        let bytes = transcript_bytes(&self.items);
        let turns = self.state.turns;
        let mut suffix: u64 = 1;
        loop {
            let kept = if suffix == 1 {
                format!("{KEPT_TRANSCRIPTS_DIRECTORY_NAME}/{turns}.json")
            } else {
                format!("{KEPT_TRANSCRIPTS_DIRECTORY_NAME}/{turns}-{suffix}.json")
            };
            let path = self.directory.join(&kept);
            match OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(PRIVATE_MODE)
                .open(&path)
            {
                Ok(mut file) => {
                    file.write_all(&bytes)
                        .and_then(|()| file.sync_all())
                        .map_err(|error| {
                            Stop::Failed(format!("cannot write {}: {error}", path.display()))
                        })?;
                    return Ok(kept);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    suffix = suffix.checked_add(1).ok_or_else(|| {
                        Stop::Failed(format!(
                            "cannot allocate kept transcript path for turn {turns}"
                        ))
                    })?;
                }
                Err(error) => {
                    return Err(Stop::Failed(format!(
                        "cannot write {}: {error}",
                        path.display()
                    )));
                }
            }
        }
    }

    pub fn rejected(&mut self, error: &str) -> Result<(), Stop> {
        assert!(!self.is_fresh(), "a fresh transcript has nothing to drop");
        if let TranscriptPhase::Active { last_accepted_len } = self.state.phase {
            assert!(
                last_accepted_len <= self.items.len(),
                "last_accepted_len must not exceed transcript length"
            );
            let provider = self.config.provider;
            if has_tool_output(provider, &self.items[last_accepted_len..]) {
                let kept = self.keep_transcript()?;
                let replaced = stub_tool_outputs(provider, &mut self.items[last_accepted_len..]);
                assert!(
                    replaced > 0,
                    "has_tool_output reported a tool output to stub"
                );
                self.state.phase = TranscriptPhase::RolledBack;
                self.journal(JournalEvent::Rejected {
                    action: RejectAction::Rollback,
                    turn: self.state.turns,
                    kept,
                    error: error.to_owned(),
                })?;
                return self.save().map_err(Stop::Failed);
            }
        }
        self.reset_after_rejection(error)
    }

    pub fn reset_after_rejection(&mut self, error: &str) -> Result<(), Stop> {
        assert!(!self.is_fresh(), "a fresh transcript has nothing to drop");
        let error = error.to_owned();
        self.start_again(
            |_| NEUTRAL_RESET_NOTE.to_owned(),
            |turn, kept| JournalEvent::Rejected {
                action: RejectAction::Reset,
                turn,
                kept,
                error,
            },
        )
    }

    fn start_again(
        &mut self,
        note: impl FnOnce(&Path) -> String,
        event: impl FnOnce(u64, String) -> JournalEvent,
    ) -> Result<(), Stop> {
        let task = text_read(&self.directory.join(TASK_FILE_NAME)).map_err(Stop::Failed)?;
        let kept = self.keep_transcript()?;
        let path = self.directory.join(&kept);
        let provider = self.config.provider;
        self.items = vec![
            user_message(provider, &task),
            user_message(provider, &note(&path)),
        ];
        self.state.phase = TranscriptPhase::Fresh;
        self.journal(event(self.state.turns, kept))?;
        self.save().map_err(Stop::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn save_saturates_elapsed_seconds_when_seconds_before_is_u64_max() {
        let root = std::env::temp_dir().join(format!(
            "smenos-session-seconds-overflow-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let session_dir = root.join("session");
        let workdir = root.join("work");
        assert!(std::fs::create_dir_all(&session_dir).is_ok());
        assert!(std::fs::create_dir_all(&workdir).is_ok());
        assert!(std::fs::write(session_dir.join("prompt.md"), "prompt").is_ok());
        assert!(std::fs::write(session_dir.join("task.md"), "task").is_ok());
        let config = json!({
            "model": "m",
            "reasoning_effort": "high",
            "workdir": workdir,
            "api_base": "http://127.0.0.1:1",
            "auth_file": "../auth.json",
            "bash_timeout_seconds": 30,
            "bash_timeout_seconds_max": 60,
            "bash_output_bytes_max": 64,
            "context_window_tokens": 4000,
            "model_call_seconds_max": 60,
            "retries": 1,
            "retry_wait_seconds": 0,
            "refusals_max": 1,
        });
        assert!(std::fs::write(session_dir.join("config.json"), config.to_string()).is_ok());
        let Ok(mut session) = Session::open(&session_dir) else {
            panic!("session must open");
        };
        session.seconds_before = u64::MAX;
        if let Some(earlier) = Instant::now().checked_sub(Duration::from_secs(2)) {
            session.started = earlier;
            let result = session.save();
            assert!(result.is_ok(), "save failed: {result:?}");
            assert_eq!(session.state.seconds, u64::MAX);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
