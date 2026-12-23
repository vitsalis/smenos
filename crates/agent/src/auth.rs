use crate::session::{Config, Provider, file_write_atomic, unix_seconds};
use serde_json::{Map, Value, json};
use std::fs::OpenOptions;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REFRESH_WITHIN_SECONDS: u64 = 300;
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

fn validate_authority(authority: &str, default_port: Option<u16>) -> Result<(), String> {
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
        let _: Ipv6Addr = ipv6_raw
            .parse()
            .map_err(|_| format!("invalid IPv6 host {ipv6_raw:?}"))?;
        if suffix.is_empty() {
            let _ = default_port.ok_or_else(|| "missing port".to_owned())?;
        } else if let Some(port_raw) = suffix.strip_prefix(':') {
            let _ = parse_port(port_raw)?;
        } else {
            return Err(format!("unexpected text after IPv6 host: {suffix:?}"));
        }
        return Ok(());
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
    Ok(())
}

pub fn validate_base_url(raw: &str) -> Result<(), String> {
    if has_invalid_url_bytes(raw) {
        return Err("URL contains whitespace or control characters".to_owned());
    }
    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err("URL must start with http:// or https://".to_owned());
    };
    let default_port = match scheme_raw.to_ascii_lowercase().as_str() {
        "http" => DEFAULT_HTTP_PORT,
        "https" => DEFAULT_HTTPS_PORT,
        _ => {
            return Err(format!(
                "unsupported URL scheme {scheme_raw:?}; use http or https"
            ));
        }
    };
    if rest.contains('?') || rest.contains('#') {
        return Err("base URL must not contain a query string or fragment".to_owned());
    }
    let split_at = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..split_at];
    validate_authority(authority, Some(default_port))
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

fn validate_provider_field(
    fields: &Map<String, Value>,
    expected: Provider,
    label: &str,
) -> Result<(), String> {
    match fields.get("provider") {
        None | Some(Value::Null) => Ok(()),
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

fn validate_static_token_fields_labeled(
    label: &str,
    fields: &Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    let wrong = |what: &str| {
        format!(
            "{label} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)"
        )
    };
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_oauth {
        return Err(format!(
            "{label} contains OAuth fields (access_token, refresh_token, client_id); this provider requires a static {key}"
        ));
    }
    let token = fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| is_valid_bearer_token(value))
        .map(str::to_owned)
        .ok_or_else(|| wrong(&format!("has no valid non-empty string {key}")))?;
    match fields.get("expires_at") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let expires_at = value
                .as_u64()
                .ok_or_else(|| wrong("has a non-integer expires_at"))?;
            if expires_at <= unix_seconds() {
                return Err(format!("{label} has expired; sign in again"));
            }
        }
    }
    Ok(token)
}

fn read_auth_object(
    path: &Path,
    expose_path: bool,
    expected_schema: &str,
) -> Result<Map<String, Value>, String> {
    let label = auth_file_label(path, expose_path);
    let bytes = std::fs::read(path).map_err(|error| {
        if expose_path {
            format!("{label} cannot be read: {error}; {expected_schema}")
        } else {
            format!("{label} cannot be read on the host; {expected_schema}")
        }
    })?;
    serde_json::from_slice::<Map<String, Value>>(&bytes)
        .map_err(|_| format!("{label} is not a JSON object; {expected_schema}"))
}

fn static_token_read_for_provider(
    path: &Path,
    provider: Provider,
    key: &str,
    expose_path: bool,
) -> Result<String, String> {
    let label = auth_file_label(path, expose_path);
    let schema = format!(
        "it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)"
    );
    let fields = read_auth_object(path, expose_path, &schema)?;
    validate_provider_field(&fields, provider, &label)?;
    validate_static_token_fields_labeled(&label, &fields, key)
}

fn openai_credential_read_inner(
    path: &Path,
    expose_path: bool,
) -> Result<OpenAiCredential, String> {
    let label = auth_file_label(path, expose_path);
    let schema = "it must be a JSON object with api_key or with access_token, refresh_token, client_id and expires_at (unix seconds)";
    let wrong = |what: &str| format!("{label} {what}; {schema}");
    let fields = read_auth_object(path, expose_path, schema)?;
    validate_provider_field(&fields, Provider::OpenAiResponses, &label)?;
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_api_key && has_oauth {
        return Err(format!(
            "{label} mixes api_key with OAuth fields (access_token, refresh_token, client_id); keep only api_key or only OAuth credentials"
        ));
    }
    if has_api_key {
        return validate_static_token_fields_labeled(&label, &fields, "api_key")
            .map(OpenAiCredential::ApiKey);
    }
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
    Ok(OpenAiCredential::OAuth(OpenAiLogin {
        access_token,
        refresh_token,
        client_id,
        expires_at: fields
            .get("expires_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| wrong("has no integer expires_at"))?,
        fields,
    }))
}

pub fn validate_auth_file_for_provider(path: &Path, provider: Provider) -> Result<(), String> {
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            static_token_read_for_provider(path, provider, "api_key", true).map(|_| ())
        }
        Provider::OpenAiResponses => openai_credential_read_inner(path, true).map(|_| ()),
    }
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
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            return static_token_read_for_provider(auth_file, provider, "api_key", expose_path)
                .map_err(AuthError::Fatal);
        }
        Provider::OpenAiResponses => {}
    }
    match openai_credential_read_inner(auth_file, expose_path).map_err(AuthError::Fatal)? {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(_) => {}
    }
    let mut lock_path = auth_file.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .and_then(|lock| {
            lock.lock()?;
            Ok(lock)
        })
        .map_err(|error| {
            if expose_path {
                AuthError::Fatal(format!("cannot lock {}: {error}", lock_path.display()))
            } else {
                AuthError::Fatal("cannot lock the configured login file on the host".to_owned())
            }
        })?;
    let login =
        match openai_credential_read_inner(auth_file, expose_path).map_err(AuthError::Fatal)? {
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
    let refreshed = refresh_openai(
        http,
        resolved_auth_base,
        auth_file,
        login,
        timeout,
        expose_path,
    )?;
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
        config.auth_base.as_deref(),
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
    timeout: Option<Duration>,
    expose_path: bool,
) -> Result<String, AuthError> {
    let url = format!(
        "{}/api/accounts/oauth/token",
        auth_base.trim_end_matches('/')
    );
    let request = match timeout {
        Some(limit) => http.post(&url).config().timeout_global(Some(limit)).build(),
        None => http.post(&url),
    };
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
    let body = response.into_body().read_to_string().map_err(|error| {
        classify_transport_error(
            &format!("the login refresh at {url} failed while reading the reply"),
            error,
        )
    })?;
    let (access_token, refresh_token, expires_at) =
        parse_oauth_token_response(&body, &wrong_message).map_err(AuthError::Fatal)?;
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
