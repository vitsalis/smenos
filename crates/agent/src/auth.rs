use crate::session::{Config, Provider, file_write_atomic, unix_seconds};
use serde_json::{Map, Value, json};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REFRESH_WITHIN_SECONDS: u64 = 300;
pub const OPENAI_AUTH_BASE_DEFAULT: &str = "https://auth.openai.com";
pub const OPENAI_REFRESH_RESOURCE: &str = "https://api.openai.com/v1";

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

pub fn validate_static_token_fields(
    path: &Path,
    fields: &Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)",
            path.display()
        )
    };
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
                return Err(format!(
                    "the login in {} has expired; sign in again",
                    path.display()
                ));
            }
        }
    }
    Ok(token)
}

pub fn static_token_read(path: &Path, key: &str) -> Result<String, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)",
            path.display()
        )
    };
    let bytes = std::fs::read(path).map_err(|error| wrong(&format!("cannot be read: {error}")))?;
    let fields: Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| wrong("is not a JSON object"))?;
    validate_static_token_fields(path, &fields, key)
}

pub fn openai_credential_read(path: &Path) -> Result<OpenAiCredential, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with api_key or with access_token, refresh_token, client_id and expires_at (unix seconds)",
            path.display()
        )
    };
    let bytes = std::fs::read(path).map_err(|error| wrong(&format!("cannot be read: {error}")))?;
    let fields: Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| wrong("is not a JSON object"))?;
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_api_key && has_oauth {
        return Err(format!(
            "the login file {} mixes api_key with OAuth fields (access_token, refresh_token, client_id); keep only api_key or only OAuth credentials",
            path.display()
        ));
    }
    if has_api_key {
        return validate_static_token_fields(path, &fields, "api_key")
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
    Ok(OpenAiCredential::OAuth(OpenAiLogin {
        access_token,
        refresh_token: text("refresh_token")?,
        client_id: text("client_id")?,
        expires_at: fields
            .get("expires_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| wrong("has no integer expires_at"))?,
        fields,
    }))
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

pub fn resolve_token(
    http: &ureq::Agent,
    provider: Provider,
    auth_base: Option<&str>,
    auth_file: &Path,
    timeout: Option<Duration>,
) -> Result<String, AuthError> {
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            return static_token_read(auth_file, "api_key").map_err(AuthError::Fatal);
        }
        Provider::OpenAiResponses => {}
    }
    match openai_credential_read(auth_file).map_err(AuthError::Fatal)? {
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
            AuthError::Fatal(format!("cannot lock {}: {error}", lock_path.display()))
        })?;
    let login = match openai_credential_read(auth_file).map_err(AuthError::Fatal)? {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(login) => login,
    };
    let resolved_auth_base = auth_base.unwrap_or(OPENAI_AUTH_BASE_DEFAULT);
    let refreshed = refresh_openai(http, resolved_auth_base, auth_file, login, timeout)?;
    drop(lock);
    Ok(refreshed)
}

pub(crate) fn token(
    http: &ureq::Agent,
    config: &Config,
    auth_file: &Path,
) -> Result<String, crate::model::Failure> {
    resolve_token(
        http,
        config.provider,
        Some(config.auth_base()),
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
    if status == 429 || status >= 500 {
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
    let body = response
        .into_body()
        .read_to_string()
        .map_err(|_| AuthError::Fatal(wrong_message.clone()))?;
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
    file_write_atomic(auth_file, &bytes).map_err(AuthError::Fatal)?;
    Ok(access_token)
}
