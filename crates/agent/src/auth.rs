use crate::session::{Config, Provider, file_write_atomic, unix_seconds};
use serde_json::{Map, Value, json};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::Ipv6Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const AUTH_FILE_BYTES_MAX: u64 = 1024 * 1024;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4_000;
#[cfg(target_os = "linux")]
const O_CLOEXEC: i32 = 0o2_000_000;

const REFRESH_WITHIN_SECONDS: u64 = 300;
const REFRESH_TIMEOUT_MAX: Duration = Duration::from_secs(60);
const PRIVATE_LOCK_MODE: u32 = 0o600;
const DEFAULT_HTTP_PORT: u16 = 80;
const DEFAULT_HTTPS_PORT: u16 = 443;
pub const OPENAI_AUTH_BASE_DEFAULT: &str = "https://auth.openai.com";
pub const OPENAI_REFRESH_RESOURCE: &str = "https://api.openai.com/v1";

fn has_invalid_url_bytes(value: &str) -> bool {
    value.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.starts_with('.') || host.starts_with('-') || host.ends_with('-') {
        return false;
    }
    if host.contains("..") {
        return false;
    }
    host.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid port {raw:?}"));
    }
    raw.parse::<u16>()
        .map_err(|_| format!("port {raw:?} is out of range 1..=65535"))
}

fn is_loopback_ipv4_or_hostname(host: &str) -> bool {
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}

fn validate_authority(authority: &str, default_port: Option<u16>) -> Result<bool, String> {
    if authority.is_empty() {
        return Err("missing host".to_owned());
    }
    if authority.contains('@') {
        return Err("userinfo in URL is not allowed".to_owned());
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6_raw, suffix)) = rest.split_once(']') else {
            return Err("unclosed IPv6 bracket in host".to_owned());
        };
        let ipv6: Ipv6Addr = ipv6_raw
            .parse()
            .map_err(|_| format!("invalid IPv6 host {ipv6_raw:?}"))?;
        if suffix.is_empty() {
            let _ = default_port.ok_or_else(|| "missing port".to_owned())?;
        } else if let Some(port_raw) = suffix.strip_prefix(':') {
            let _ = parse_port(port_raw)?;
        } else {
            return Err(format!("unexpected text after IPv6 host: {suffix:?}"));
        }
        return Ok(ipv6 == Ipv6Addr::LOCALHOST);
    }
    if authority.contains('[') || authority.contains(']') {
        return Err("unexpected bracket in host".to_owned());
    }
    let host_raw = match authority.split_once(':') {
        Some((host_part, port_part)) => {
            if port_part.contains(':') {
                return Err("IPv6 host must be enclosed in brackets".to_owned());
            }
            let _ = parse_port(port_part)?;
            host_part
        }
        None => {
            let _ = default_port.ok_or_else(|| "missing port".to_owned())?;
            authority
        }
    };
    if !is_valid_hostname(host_raw) {
        return Err(format!("invalid host {host_raw:?}"));
    }
    Ok(is_loopback_ipv4_or_hostname(host_raw))
}

pub fn validate_base_url(raw: &str) -> Result<(), String> {
    if has_invalid_url_bytes(raw) {
        return Err("URL contains whitespace or control characters".to_owned());
    }
    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err("URL must start with https:// (or http:// for loopback)".to_owned());
    };
    let (is_http, default_port) = match scheme_raw.to_ascii_lowercase().as_str() {
        "http" => (true, DEFAULT_HTTP_PORT),
        "https" => (false, DEFAULT_HTTPS_PORT),
        _ => {
            return Err(format!(
                "unsupported URL scheme {scheme_raw:?}; use https (or http for loopback)"
            ));
        }
    };
    if rest.contains('?') || rest.contains('#') {
        return Err("base URL must not contain a query string or fragment".to_owned());
    }
    let split_at = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..split_at];
    let is_loopback = validate_authority(authority, Some(default_port))?;
    if is_http && !is_loopback {
        return Err(
            "plain http:// is only allowed for loopback hosts (127.0.0.1, localhost, [::1]); use https://"
                .to_owned(),
        );
    }
    Ok(())
}

#[derive(Debug)]
pub enum AuthError {
    Connection(String),
    Retry(String),
    Fatal(String),
}

impl AuthError {
    pub fn into_message(self) -> String {
        match self {
            AuthError::Connection(message)
            | AuthError::Retry(message)
            | AuthError::Fatal(message) => message,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    ApiKey,
    OAuth,
}

impl CredentialKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialKind::ApiKey => "api_key",
            CredentialKind::OAuth => "oauth",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountAuthStatus {
    Valid,
    Expired,
    Refreshable,
    Invalid,
}

impl AccountAuthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountAuthStatus::Valid => "valid",
            AccountAuthStatus::Expired => "expired",
            AccountAuthStatus::Refreshable => "refreshable",
            AccountAuthStatus::Invalid => "invalid",
        }
    }
}

pub struct OpenAiLogin {
    pub fields: Map<String, Value>,
    pub access_token: String,
    pub refresh_token: String,
    pub client_id: String,
    pub expires_at: u64,
}

pub enum OpenAiCredential {
    ApiKey(String),
    OAuth(OpenAiLogin),
}

pub fn is_valid_bearer_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

pub fn lock_auth_file(auth_file: &Path) -> std::io::Result<File> {
    let mut lock_path = auth_file.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(PRIVATE_LOCK_MODE)
        .open(lock_path)?;
    lock.lock()?;
    Ok(lock)
}

pub fn classify_transport_error(what: &str, error: ureq::Error) -> AuthError {
    let reason = format!("{what}: {error}");
    match error {
        ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            AuthError::Connection(reason)
        }
        ureq::Error::ConnectProxyFailed(ref detail)
            if detail.starts_with("proxy server responded 502/")
                || detail == "proxy server did not respond" =>
        {
            AuthError::Connection(reason)
        }
        ureq::Error::ConnectProxyFailed(ref detail)
            if detail.starts_with("proxy server responded 403/")
                || detail.starts_with("proxy server responded 400/") =>
        {
            AuthError::Fatal(reason)
        }
        _ => AuthError::Retry(reason),
    }
}

fn auth_file_label(path: &Path, expose_path: bool) -> String {
    if expose_path {
        format!("the login file {}", path.display())
    } else {
        "the configured login file".to_owned()
    }
}

fn has_oauth_fields(fields: &Map<String, Value>) -> bool {
    fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id")
}

fn validate_provider_field(
    fields: &Map<String, Value>,
    expected: Provider,
    label: &str,
) -> Result<(), String> {
    match fields.get("provider") {
        None => Ok(()),
        Some(value) => {
            let found = serde_json::from_value::<Provider>(value.clone()).map_err(|_| {
                format!(
                    "{label} has invalid provider {value}; expected \"{}\"",
                    expected.as_str()
                )
            })?;
            if found != expected {
                return Err(format!(
                    "{label} is for provider \"{}\", which does not match configured provider \"{}\"",
                    found.as_str(),
                    expected.as_str()
                ));
            }
            Ok(())
        }
    }
}

enum AuthValidationError {
    Expired(String),
    Invalid(String),
}

impl AuthValidationError {
    fn into_message(self) -> String {
        match self {
            AuthValidationError::Expired(message) | AuthValidationError::Invalid(message) => {
                message
            }
        }
    }
}

enum StaticTokenCheck<'a> {
    Valid(&'a str),
    Expired,
    HasOAuth,
    MissingToken,
    BadExpiry,
}

fn check_static_token_fields<'a>(
    fields: &'a Map<String, Value>,
    key: &str,
    now: u64,
) -> StaticTokenCheck<'a> {
    if has_oauth_fields(fields) {
        return StaticTokenCheck::HasOAuth;
    }
    let Some(token) = fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| is_valid_bearer_token(value))
    else {
        return StaticTokenCheck::MissingToken;
    };
    match fields.get("expires_at") {
        None | Some(Value::Null) => StaticTokenCheck::Valid(token),
        Some(value) => match value.as_u64() {
            Some(expires_at) if expires_at <= now => StaticTokenCheck::Expired,
            Some(_) => StaticTokenCheck::Valid(token),
            None => StaticTokenCheck::BadExpiry,
        },
    }
}

fn validate_static_token_fields_labeled(
    label: &str,
    fields: &Map<String, Value>,
    key: &str,
    now: u64,
) -> Result<String, AuthValidationError> {
    let wrong = |what: &str| {
        AuthValidationError::Invalid(format!(
            "{label} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)"
        ))
    };
    match check_static_token_fields(fields, key, now) {
        StaticTokenCheck::Valid(token) => Ok(token.to_owned()),
        StaticTokenCheck::Expired => Err(AuthValidationError::Expired(format!(
            "{label} has expired; sign in again"
        ))),
        StaticTokenCheck::HasOAuth => Err(AuthValidationError::Invalid(format!(
            "{label} contains OAuth fields (access_token, refresh_token, client_id); this provider requires a static {key}"
        ))),
        StaticTokenCheck::MissingToken => {
            Err(wrong(&format!("has no valid non-empty string {key}")))
        }
        StaticTokenCheck::BadExpiry => Err(wrong("has a non-integer expires_at")),
    }
}

fn parse_openai_oauth_fields(
    label: &str,
    schema: &str,
    fields: Map<String, Value>,
) -> Result<OpenAiLogin, String> {
    let wrong = |what: &str| format!("{label} {what}; {schema}");
    let text = |name: &str| {
        fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| wrong(&format!("has no string {name}")))
    };
    let access_token = text("access_token")?;
    if !is_valid_bearer_token(&access_token) {
        return Err(wrong("has no valid non-empty string access_token"));
    }
    let refresh_token = text("refresh_token")?;
    if refresh_token.is_empty() {
        return Err(wrong("has an empty refresh_token"));
    }
    let client_id = text("client_id")?;
    if client_id.is_empty() {
        return Err(wrong("has an empty client_id"));
    }
    match fields.get("auth_base") {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => {
            validate_base_url(raw).map_err(|error| {
                format!("{label} has an invalid auth_base URL: {error}; {schema}")
            })?;
        }
        Some(_) => {
            return Err(wrong("has an invalid auth_base URL"));
        }
    }
    let expires_at = fields
        .get("expires_at")
        .and_then(Value::as_u64)
        .ok_or_else(|| wrong("has no integer expires_at"))?;
    Ok(OpenAiLogin {
        access_token,
        refresh_token,
        client_id,
        expires_at,
        fields,
    })
}

fn parse_credential_fields(
    fields: &Map<String, Value>,
    provider: Provider,
    now: u64,
    label: &str,
    oauth_schema: &str,
) -> Result<OpenAiCredential, AuthValidationError> {
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = has_oauth_fields(fields);
    if has_api_key && has_oauth {
        return Err(AuthValidationError::Invalid(format!(
            "{label} mixes api_key with OAuth fields (access_token, refresh_token, client_id); keep only api_key or only OAuth credentials"
        )));
    }
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            validate_static_token_fields_labeled(label, fields, "api_key", now)
                .map(OpenAiCredential::ApiKey)
        }
        Provider::OpenAiResponses if has_api_key => {
            validate_static_token_fields_labeled(label, fields, "api_key", now)
                .map(OpenAiCredential::ApiKey)
        }
        Provider::OpenAiResponses => parse_openai_oauth_fields(label, oauth_schema, fields.clone())
            .map(OpenAiCredential::OAuth)
            .map_err(AuthValidationError::Invalid),
    }
}

pub fn classify_account_fields(
    fields: &Map<String, Value>,
    now: u64,
) -> (Option<Provider>, CredentialKind, AccountAuthStatus) {
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = has_oauth_fields(fields);
    let fallback_kind = if !has_api_key && has_oauth {
        CredentialKind::OAuth
    } else {
        CredentialKind::ApiKey
    };
    let provider = fields
        .get("provider")
        .and_then(|raw| serde_json::from_value::<Provider>(raw.clone()).ok());
    let Some(provider) = provider else {
        return (None, fallback_kind, AccountAuthStatus::Invalid);
    };
    match parse_credential_fields(fields, provider, now, "account", "oauth") {
        Ok(OpenAiCredential::ApiKey(_)) => (
            Some(provider),
            CredentialKind::ApiKey,
            AccountAuthStatus::Valid,
        ),
        Ok(OpenAiCredential::OAuth(login)) => {
            let status = if login.expires_at <= now {
                AccountAuthStatus::Refreshable
            } else {
                AccountAuthStatus::Valid
            };
            (Some(provider), CredentialKind::OAuth, status)
        }
        Err(AuthValidationError::Expired(_)) => (
            Some(provider),
            CredentialKind::ApiKey,
            AccountAuthStatus::Expired,
        ),
        Err(AuthValidationError::Invalid(_)) => {
            (Some(provider), fallback_kind, AccountAuthStatus::Invalid)
        }
    }
}

fn read_auth_object(
    path: &Path,
    expose_path: bool,
    expected_schema: &str,
) -> Result<Map<String, Value>, String> {
    let label = auth_file_label(path, expose_path);
    let read_err = |error: std::io::Error| {
        if expose_path {
            format!("{label} cannot be read: {error}; {expected_schema}")
        } else {
            format!("{label} cannot be read on the host; {expected_schema}")
        }
    };
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    opts.custom_flags(O_NONBLOCK | O_CLOEXEC);
    let file = opts.open(path).map_err(read_err)?;
    let meta = file.metadata().map_err(read_err)?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} is not a regular file; {expected_schema}"));
    }
    if meta.len() > AUTH_FILE_BYTES_MAX {
        return Err(format!(
            "{label} exceeds {AUTH_FILE_BYTES_MAX} bytes; {expected_schema}"
        ));
    }
    let mut bytes = Vec::new();
    file.take(AUTH_FILE_BYTES_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(read_err)?;
    if bytes.len() as u64 > AUTH_FILE_BYTES_MAX {
        return Err(format!(
            "{label} exceeds {AUTH_FILE_BYTES_MAX} bytes; {expected_schema}"
        ));
    }
    serde_json::from_slice::<Map<String, Value>>(&bytes)
        .map_err(|_| format!("{label} is not a JSON object; {expected_schema}"))
}

fn credential_schema_for_provider(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            "it must be a JSON object with a non-empty string api_key (and optional integer expires_at in unix seconds)"
        }
        Provider::OpenAiResponses => {
            "it must be a JSON object with api_key or with access_token, refresh_token, client_id and expires_at (unix seconds)"
        }
    }
}

fn read_credential_for_provider(
    path: &Path,
    provider: Provider,
    expose_path: bool,
) -> Result<OpenAiCredential, String> {
    let label = auth_file_label(path, expose_path);
    let schema = credential_schema_for_provider(provider);
    let fields = read_auth_object(path, expose_path, schema)?;
    validate_provider_field(&fields, provider, &label)?;
    parse_credential_fields(&fields, provider, unix_seconds(), &label, schema)
        .map_err(AuthValidationError::into_message)
}

pub fn validate_auth_file_for_provider(path: &Path, provider: Provider) -> Result<(), String> {
    read_credential_for_provider(path, provider, true).map(|_| ())
}

pub fn parse_oauth_token_response(
    body: &str,
    wrong_message: &str,
) -> Result<(String, String, u64), String> {
    let wrong = || wrong_message.to_owned();
    let answer: Value = serde_json::from_str(body).map_err(|_| wrong())?;
    let (Some(access_token), Some(refresh_token), Some(expires_in)) = (
        answer["access_token"]
            .as_str()
            .filter(|value| is_valid_bearer_token(value)),
        answer["refresh_token"]
            .as_str()
            .filter(|value| !value.is_empty()),
        answer["expires_in"].as_u64().filter(|value| *value > 0),
    ) else {
        return Err(wrong());
    };
    let expires_at = unix_seconds().checked_add(expires_in).ok_or_else(wrong)?;
    Ok((
        access_token.to_owned(),
        refresh_token.to_owned(),
        expires_at,
    ))
}

fn parse_oauth_refresh_response(
    body: &str,
    existing_refresh_token: &str,
    wrong_message: &str,
) -> Result<(String, String, u64), String> {
    let wrong = || wrong_message.to_owned();
    let answer: Value = serde_json::from_str(body).map_err(|_| wrong())?;
    let (Some(access_token), Some(expires_in)) = (
        answer["access_token"]
            .as_str()
            .filter(|value| is_valid_bearer_token(value)),
        answer["expires_in"].as_u64().filter(|value| *value > 0),
    ) else {
        return Err(wrong());
    };
    let refresh_token = match answer.get("refresh_token") {
        None | Some(Value::Null) => existing_refresh_token.to_owned(),
        Some(Value::String(token)) if !token.is_empty() => token.clone(),
        Some(_) => return Err(wrong()),
    };
    let expires_at = unix_seconds().checked_add(expires_in).ok_or_else(wrong)?;
    Ok((access_token.to_owned(), refresh_token, expires_at))
}

fn fresh(login: &OpenAiLogin) -> bool {
    login.expires_at > unix_seconds().saturating_add(REFRESH_WITHIN_SECONDS)
}

fn resolve_token_inner(
    http: &ureq::Agent,
    provider: Provider,
    auth_base: Option<&str>,
    auth_file: &Path,
    timeout: Option<Duration>,
    expose_path: bool,
) -> Result<String, AuthError> {
    match read_credential_for_provider(auth_file, provider, expose_path)
        .map_err(AuthError::Fatal)?
    {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(_) => {}
    }
    let lock = lock_auth_file(auth_file).map_err(|error| {
        if expose_path {
            let mut lock_path = auth_file.as_os_str().to_owned();
            lock_path.push(".lock");
            AuthError::Fatal(format!(
                "cannot lock {}: {error}",
                PathBuf::from(lock_path).display()
            ))
        } else {
            AuthError::Fatal("cannot lock the configured login file on the host".to_owned())
        }
    })?;
    let login = match read_credential_for_provider(auth_file, provider, expose_path)
        .map_err(AuthError::Fatal)?
    {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(login) => login,
    };
    let file_auth_base = login
        .fields
        .get("auth_base")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let resolved_auth_base = file_auth_base
        .as_deref()
        .or(auth_base)
        .unwrap_or(OPENAI_AUTH_BASE_DEFAULT);
    validate_base_url(resolved_auth_base)
        .map_err(|error| AuthError::Fatal(format!("invalid auth_base URL: {error}")))?;
    let refresh_timeout =
        timeout.map_or(REFRESH_TIMEOUT_MAX, |limit| limit.min(REFRESH_TIMEOUT_MAX));
    let login_expires_at = login.expires_at;
    let unexpired_fallback =
        (login_expires_at > unix_seconds()).then(|| login.access_token.clone());
    let refreshed = match refresh_openai(
        http,
        resolved_auth_base,
        auth_file,
        login,
        refresh_timeout,
        expose_path,
    ) {
        Ok(token) => token,
        Err(error @ (AuthError::Connection(_) | AuthError::Retry(_))) => {
            if let Some(existing) = unexpired_fallback
                && unix_seconds() < login_expires_at
            {
                drop(lock);
                return Ok(existing);
            }
            return Err(error);
        }
        Err(fatal) => return Err(fatal),
    };
    drop(lock);
    Ok(refreshed)
}

pub fn resolve_token(
    http: &ureq::Agent,
    provider: Provider,
    auth_base: Option<&str>,
    auth_file: &Path,
    timeout: Option<Duration>,
) -> Result<String, AuthError> {
    resolve_token_inner(http, provider, auth_base, auth_file, timeout, true)
}

pub fn resolve_token_for_proxy(
    http: &ureq::Agent,
    provider: Provider,
    auth_base: Option<&str>,
    auth_file: &Path,
    timeout: Option<Duration>,
) -> Result<String, AuthError> {
    resolve_token_inner(http, provider, auth_base, auth_file, timeout, false)
}

pub(crate) fn token(
    http: &ureq::Agent,
    config: &Config,
    auth_file: &Path,
) -> Result<String, crate::model::Failure> {
    resolve_token(
        http,
        config.provider,
        None,
        auth_file,
        Some(Duration::from_secs(config.model_call_seconds_max)),
    )
    .map_err(crate::model::Failure::from)
}

fn refresh_openai(
    http: &ureq::Agent,
    auth_base: &str,
    auth_file: &Path,
    mut login: OpenAiLogin,
    timeout: Duration,
    expose_path: bool,
) -> Result<String, AuthError> {
    let url = format!(
        "{}/api/accounts/oauth/token",
        auth_base.trim_end_matches('/')
    );
    let request = http
        .post(&url)
        .config()
        .timeout_global(Some(timeout))
        .build();
    let response = request
        .send_form([
            ("grant_type", "refresh_token"),
            ("client_id", login.client_id.as_str()),
            ("refresh_token", login.refresh_token.as_str()),
            ("resource", OPENAI_REFRESH_RESOURCE),
        ])
        .map_err(|error| {
            classify_transport_error(&format!("the login refresh at {url} failed"), error)
        })?;
    let status = response.status().as_u16();
    if status == 408 || status == 429 || status >= 500 {
        return Err(AuthError::Retry(format!(
            "the login refresh at {url} answered {status}"
        )));
    }
    if status != 200 {
        return Err(AuthError::Fatal(format!(
            "the login refresh at {url} was refused with status {status}; log in again"
        )));
    }
    let wrong_message = format!(
        "the login refresh at {url} did not answer with access_token, refresh_token and expires_in"
    );
    let body_bytes = response
        .into_body()
        .with_config()
        .limit(1024 * 1024)
        .read_to_vec()
        .map_err(|error| {
            classify_transport_error(
                &format!("the login refresh at {url} failed while reading the reply"),
                error,
            )
        })?;
    let body =
        String::from_utf8(body_bytes).map_err(|_| AuthError::Fatal(wrong_message.clone()))?;
    let (access_token, refresh_token, expires_at) =
        parse_oauth_refresh_response(&body, &login.refresh_token, &wrong_message)
            .map_err(AuthError::Fatal)?;
    login
        .fields
        .insert("access_token".to_owned(), json!(access_token));
    login
        .fields
        .insert("refresh_token".to_owned(), json!(refresh_token));
    login
        .fields
        .insert("expires_at".to_owned(), json!(expires_at));
    let Ok(bytes) = serde_json::to_vec(&login.fields) else {
        unreachable!("a JSON object serializes");
    };
    file_write_atomic(auth_file, &bytes).map_err(|error| {
        if expose_path {
            AuthError::Fatal(error)
        } else {
            AuthError::Fatal("cannot save refreshed login file on the host".to_owned())
        }
    })?;
    Ok(access_token)
}
