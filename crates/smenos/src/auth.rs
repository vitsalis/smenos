use crate::cli::{AUTH_LOGIN_USAGE, parse_provider_shorthand, split_flag, take_flag_value};
use crate::config::{Provider, clean_absolute_path};
use crate::fs_safe::{
    canonicalize_account_auth_file, chmod_dir_exact_nofollow, chmod_dir_nofollow,
    open_append_regular_in_dir_nofollow, open_dir_nofollow, path_exists_nofollow,
    read_confined_account_auth_bytes, remove_dir_all_safe,
};
use crate::proxy::validate_base_url;
use agent::auth::{
    OPENAI_AUTH_BASE_DEFAULT, OPENAI_REFRESH_RESOURCE, classify_account_fields,
    is_valid_bearer_token, lock_auth_file, parse_oauth_token_response,
};
use agent::{file_write_atomic, unix_seconds};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, IsTerminal, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const ACCOUNT_NAME_MAX_LEN: usize = 64;
pub const ACCOUNTS_DIR_NAME: &str = "accounts";
pub const AUTH_FILE_NAME: &str = "auth.json";
const PRIVATE_DIR_MODE: u32 = 0o700;
const CALLBACK_OK_BODY: &str = "Sign-in complete; you may close this tab.";
const OAUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const OAUTH_CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);
const OAUTH_TOKEN_TIMEOUT: Duration = Duration::from_secs(60);
const CALLBACK_HEAD_BYTES_MAX: usize = 16 * 1024;
const AUTH_FILE_BYTES_MAX: u64 = 1024 * 1024;

pub fn is_valid_account_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= ACCOUNT_NAME_MAX_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
}

pub fn validate_account_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!(
            "account name is empty; use 1..={ACCOUNT_NAME_MAX_LEN} ASCII lowercase letters, digits, '_' or '-', starting with a letter or digit"
        ));
    }
    if name.len() > ACCOUNT_NAME_MAX_LEN {
        return Err(format!(
            "account name {name:?} exceeds {ACCOUNT_NAME_MAX_LEN} characters; give a shorter name"
        ));
    }
    if !is_valid_account_name(name) {
        return Err(format!(
            "account name {name:?} is invalid; start with [a-z0-9] and use only [a-z0-9_-]"
        ));
    }
    Ok(())
}

pub fn default_account_for_provider(provider: Provider) -> &'static str {
    match provider {
        Provider::OpenAiResponses => "openai",
        Provider::Anthropic => "anthropic",
        Provider::OpenRouter => "openrouter",
    }
}

pub fn login_command_hint(provider: Provider, account: &str) -> String {
    let provider_arg = default_account_for_provider(provider);
    if account == provider_arg {
        format!("smenos auth login {provider_arg}")
    } else {
        format!("smenos auth login {provider_arg} --account {account}")
    }
}

pub fn validate_and_canonicalize_account_auth(
    auth_file: &Path,
    account: &str,
    provider: Provider,
) -> Result<PathBuf, String> {
    if !path_exists_nofollow(auth_file) {
        return Err(format!(
            "account {account:?} has no login file at {}; run `{}`",
            auth_file.display(),
            login_command_hint(provider, account)
        ));
    }
    let canonical = canonicalize_account_auth_file(auth_file, account)?;
    agent::auth::validate_auth_file_for_provider(&canonical, provider)
        .map_err(|error| format!("account {account:?}: {error}"))?;
    Ok(canonical)
}

fn normalize_clean_abs(path: &Path) -> PathBuf {
    assert!(path.is_absolute(), "expected an absolute path");
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => unreachable!("clean absolute path has no '..'"),
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn env_utf8_nonempty(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(raw) if raw.is_empty() => Ok(None),
        Ok(raw) => Ok(Some(raw)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "{name} is not valid UTF-8; set {name} to a valid UTF-8 absolute path"
        )),
    }
}

pub fn home_dir() -> Result<PathBuf, String> {
    let raw = env_utf8_nonempty("HOME")?
        .ok_or_else(|| "HOME is not set; set HOME or SMENOS_CONFIG_DIR".to_owned())?;
    clean_absolute_path(Path::new(&raw), "HOME")?;
    Ok(normalize_clean_abs(Path::new(&raw)))
}

pub fn config_root() -> Result<PathBuf, String> {
    if let Some(raw) = env_utf8_nonempty("SMENOS_CONFIG_DIR")? {
        clean_absolute_path(Path::new(&raw), "SMENOS_CONFIG_DIR")?;
        return Ok(normalize_clean_abs(Path::new(&raw)));
    }
    if let Some(raw) = env_utf8_nonempty("XDG_CONFIG_HOME")? {
        clean_absolute_path(Path::new(&raw), "XDG_CONFIG_HOME")?;
        return Ok(normalize_clean_abs(Path::new(&raw)).join("smenos"));
    }
    Ok(home_dir()?.join(".config").join("smenos"))
}

pub fn accounts_root() -> Result<PathBuf, String> {
    Ok(config_root()?.join(ACCOUNTS_DIR_NAME))
}

pub fn resolve_account_auth_file(account: &str) -> Result<PathBuf, String> {
    validate_account_name(account)?;
    Ok(accounts_root()?.join(account).join(AUTH_FILE_NAME))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    chmod_dir_exact_nofollow(path, PRIVATE_DIR_MODE)
}

fn parse_login_provider(raw: &str) -> Result<(Provider, &'static str), String> {
    let provider = parse_provider_shorthand(raw).ok_or_else(|| {
        format!("unknown provider {raw:?}; use openai, openai-responses, anthropic or openrouter")
    })?;
    Ok((provider, default_account_for_provider(provider)))
}

struct TtyEchoGuard(Option<File>);

impl Drop for TtyEchoGuard {
    fn drop(&mut self) {
        if let Some(tty) = self.0.take() {
            let _ = Command::new("stty")
                .arg("echo")
                .stdin(Stdio::from(tty))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn read_api_key_interactive(provider: Provider, account: &str) -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|error| format!("cannot read API key from stdin: {error}"))?;
        return Ok(line.trim().to_owned());
    }
    let tty_read = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|error| format!("cannot open /dev/tty to read API key: {error}"))?;
    let tty_stty_off = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|error| format!("cannot open /dev/tty for stty: {error}"))?;
    let tty_stty_restore = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|error| format!("cannot open /dev/tty for stty restore: {error}"))?;
    eprint!("API key for {} (account {account}): ", provider.as_str());
    let _ = std::io::stderr().flush();
    let status = Command::new("stty")
        .arg("-echo")
        .stdin(Stdio::from(tty_stty_off))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("cannot run stty -echo: {error}"))?;
    if !status.success() {
        return Err(format!("stty -echo failed with {status}"));
    }
    let _guard = TtyEchoGuard(Some(tty_stty_restore));
    let mut line = String::new();
    let read_result = BufReader::new(tty_read).read_line(&mut line);
    eprintln!();
    read_result.map_err(|error| format!("cannot read API key from /dev/tty: {error}"))?;
    Ok(line.trim().to_owned())
}

fn base64url_nopad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let (chunks, rem) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk[1]);
        let b2 = u32::from(chunk[2]);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
        out.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
        out.push(char::from(TABLE[(triple & 0x3f) as usize]));
    }
    match rem {
        [] => {}
        [r0] => {
            let b0 = u32::from(*r0);
            out.push(char::from(TABLE[((b0 >> 2) & 0x3f) as usize]));
            out.push(char::from(TABLE[((b0 << 4) & 0x3f) as usize]));
        }
        [r0, r1] => {
            let b0 = u32::from(*r0);
            let b1 = u32::from(*r1);
            let pair = (b0 << 8) | b1;
            out.push(char::from(TABLE[((pair >> 10) & 0x3f) as usize]));
            out.push(char::from(TABLE[((pair >> 4) & 0x3f) as usize]));
            out.push(char::from(TABLE[((pair << 2) & 0x3f) as usize]));
        }
        _ => unreachable!("as_chunks::<3>() remainder is 0, 1, or 2"),
    }
    out
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("truncated percent-escape in OAuth callback query".to_owned());
                }
                let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
                else {
                    return Err("invalid hex in OAuth callback query".to_owned());
                };
                out.push((hi << 4) | lo);
                i += 3;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "OAuth callback query is not valid UTF-8".to_owned())
}

fn parse_query_params(query: &str) -> Result<BTreeMap<String, String>, String> {
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_query(raw_key)?;
        let val = percent_decode_query(raw_val)?;
        params.insert(key, val);
    }
    Ok(params)
}

fn read_urandom_48() -> Result<[u8; 48], String> {
    let mut file =
        File::open("/dev/urandom").map_err(|error| format!("cannot open /dev/urandom: {error}"))?;
    let mut buf = [0_u8; 48];
    file.read_exact(&mut buf)
        .map_err(|error| format!("cannot read /dev/urandom: {error}"))?;
    Ok(buf)
}

fn send_http_plain(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn read_callback_request_target(stream: &mut TcpStream, remaining: Duration) -> Option<String> {
    let read_deadline = Instant::now() + remaining.min(OAUTH_CALLBACK_READ_TIMEOUT);
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        let left = read_deadline.checked_duration_since(Instant::now())?;
        if left.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(count) => {
                buf.extend_from_slice(&chunk[..count]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if end > CALLBACK_HEAD_BYTES_MAX {
                        send_http_plain(
                            stream,
                            "431 Request Header Fields Too Large",
                            "Header too large.",
                        );
                        return None;
                    }
                    buf.truncate(end);
                    break;
                }
                if buf.len() > CALLBACK_HEAD_BYTES_MAX {
                    send_http_plain(
                        stream,
                        "431 Request Header Fields Too Large",
                        "Header too large.",
                    );
                    return None;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let Ok(head) = std::str::from_utf8(&buf) else {
        send_http_plain(stream, "400 Bad Request", "Malformed request.");
        return None;
    };
    let request_line = head.lines().next()?;
    let parts: Vec<&str> = request_line.trim_end_matches('\r').split(' ').collect();
    let [method, target, _version] = parts.as_slice() else {
        send_http_plain(stream, "400 Bad Request", "Malformed request.");
        return None;
    };
    if *method != "GET" {
        send_http_plain(stream, "405 Method Not Allowed", "Expected GET.");
        return None;
    }
    Some((*target).to_owned())
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    expected_state: &str,
) -> Result<(String, TcpStream), String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("cannot configure OAuth callback listener: {error}"))?;
    let deadline = Instant::now() + OAUTH_CALLBACK_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err("timed out waiting for OAuth browser callback".to_owned());
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("OAuth callback accept failed: {error}")),
        };
        let _ = stream.set_nonblocking(false);
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(target) = read_callback_request_target(&mut stream, remaining) else {
            continue;
        };
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        if path != "/auth/callback" {
            send_http_plain(&mut stream, "404 Not Found", "Not found.");
            continue;
        }
        let Ok(params) = parse_query_params(query) else {
            send_http_plain(&mut stream, "400 Bad Request", "Malformed callback query.");
            continue;
        };
        if params.get("state").map(String::as_str) != Some(expected_state) {
            send_http_plain(
                &mut stream,
                "400 Bad Request",
                "Sign-in failed: OAuth state mismatch.",
            );
            continue;
        }
        if let Some(err) = params.get("error") {
            send_http_plain(
                &mut stream,
                "400 Bad Request",
                "Sign-in failed: authorization refused.",
            );
            let detail = params
                .get("error_description")
                .filter(|desc| !desc.is_empty())
                .map_or_else(|| err.clone(), |desc| format!("{err}: {desc}"));
            return Err(format!("OAuth authorization was refused ({detail})"));
        }
        let Some(code) = params.get("code").filter(|code| !code.is_empty()) else {
            send_http_plain(
                &mut stream,
                "400 Bad Request",
                "Sign-in failed: missing authorization code.",
            );
            continue;
        };
        return Ok((code.clone(), stream));
    }
}

fn login_chatgpt_oauth(client_id: &str, auth_base: &str) -> Result<(Value, TcpStream), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| format!("cannot bind loopback OAuth callback listener: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("cannot inspect loopback OAuth callback listener: {error}"))?
        .port();
    let random = read_urandom_48()?;
    let code_verifier = base64url_nopad(&random[..32]);
    let state = base64url_nopad(&random[32..]);
    assert!(
        (43..=128).contains(&code_verifier.len()),
        "PKCE code_verifier length must be within 43..=128"
    );
    let challenge_digest = agent::sha256(code_verifier.as_bytes());
    let code_challenge = base64url_nopad(&challenge_digest);
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
    let trimmed_base = auth_base.trim_end_matches('/');
    let authorize_url = format!(
        "{trimmed_base}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
        percent_encode_query(client_id),
        percent_encode_query(&redirect_uri),
        percent_encode_query(&code_challenge),
        percent_encode_query(&state),
    );
    eprintln!("Open this URL to sign in:\n{authorize_url}");
    let _ = std::io::stderr().flush();

    let (code, mut callback_stream) = wait_for_oauth_callback(&listener, &state)?;
    drop(listener);

    let token_url = format!("{trimmed_base}/api/accounts/oauth/token");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(OAUTH_TOKEN_TIMEOUT))
            .build(),
    );
    let response = match http.post(&token_url).send_form([
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("code_verifier", code_verifier.as_str()),
        ("resource", OPENAI_REFRESH_RESOURCE),
    ]) {
        Ok(response) => response,
        Err(error) => {
            send_http_plain(
                &mut callback_stream,
                "502 Bad Gateway",
                "Sign-in failed: token exchange failed.",
            );
            return Err(format!(
                "the OAuth token exchange at {token_url} failed: {error}"
            ));
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        let cb_status = if (400..500).contains(&status) {
            "400 Bad Request"
        } else {
            "502 Bad Gateway"
        };
        send_http_plain(
            &mut callback_stream,
            cb_status,
            "Sign-in failed: token exchange was refused.",
        );
        return Err(format!(
            "the OAuth token exchange at {token_url} was refused with status {status}"
        ));
    }
    let wrong_message = format!(
        "the OAuth token exchange at {token_url} did not answer with access_token, refresh_token and expires_in"
    );
    let body = match response
        .into_body()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
    {
        Ok(body) => body,
        Err(_) => {
            send_http_plain(
                &mut callback_stream,
                "502 Bad Gateway",
                "Sign-in failed: invalid token response.",
            );
            return Err(wrong_message);
        }
    };
    let (access_token, refresh_token, expires_at) =
        match parse_oauth_token_response(&body, &wrong_message) {
            Ok(parsed) => parsed,
            Err(error) => {
                send_http_plain(
                    &mut callback_stream,
                    "502 Bad Gateway",
                    "Sign-in failed: invalid token response.",
                );
                return Err(error);
            }
        };
    let mut payload = json!({
        "provider": Provider::OpenAiResponses.as_str(),
        "access_token": access_token,
        "refresh_token": refresh_token,
        "client_id": client_id,
        "expires_at": expires_at,
    });
    if trimmed_base != OPENAI_AUTH_BASE_DEFAULT {
        payload["auth_base"] = json!(trimmed_base);
    }
    Ok((payload, callback_stream))
}

fn save_account_payload(root: &Path, account: &str, payload: &Value) -> Result<(), String> {
    let accounts_dir = root.join(ACCOUNTS_DIR_NAME);
    let account_dir = accounts_dir.join(account);
    ensure_private_dir(root)?;
    ensure_private_dir(&accounts_dir)?;
    ensure_private_dir(&account_dir)?;
    let auth_path = account_dir.join(AUTH_FILE_NAME);
    let lock = lock_auth_file(&auth_path)
        .map_err(|error| format!("cannot lock {}.lock: {error}", auth_path.display()))?;
    let Ok(mut bytes) = serde_json::to_vec_pretty(payload) else {
        unreachable!("login payload serializes to JSON");
    };
    bytes.push(b'\n');
    let result = file_write_atomic(&auth_path, &bytes);
    drop(lock);
    result
}

pub fn login(provider_raw: &str, arguments: &[String]) -> Result<(), String> {
    let (provider, default_account) = parse_login_provider(provider_raw)?;
    let mut account: Option<String> = None;
    let mut chatgpt = false;
    let mut client_id: Option<String> = None;
    let mut auth_base: Option<String> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{AUTH_LOGIN_USAGE}`"
            ));
        };
        match flag {
            "--account" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--chatgpt" => {
                if inline.is_some() {
                    return Err("--chatgpt does not take a value".to_owned());
                }
                if chatgpt {
                    return Err("--chatgpt was given more than once".to_owned());
                }
                chatgpt = true;
            }
            "--client-id" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if client_id.is_some() {
                    return Err("--client-id was given more than once".to_owned());
                }
                if raw.trim().is_empty() {
                    return Err("--client-id is blank; give an OAuth client ID".to_owned());
                }
                client_id = Some(raw.trim().to_owned());
            }
            "--auth-base" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if auth_base.is_some() {
                    return Err("--auth-base was given more than once".to_owned());
                }
                if raw.trim().is_empty() {
                    return Err("--auth-base is blank; give an OAuth base URL".to_owned());
                }
                validate_base_url(raw)
                    .map_err(|error| format!("--auth-base is not a valid URL: {error}"))?;
                auth_base = Some(raw.to_owned());
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{AUTH_LOGIN_USAGE}`"));
            }
        }
    }

    if !chatgpt && (client_id.is_some() || auth_base.is_some()) {
        return Err(
            "--client-id and --auth-base require --chatgpt; pass --chatgpt or omit them".to_owned(),
        );
    }
    let account = account.unwrap_or_else(|| default_account.to_owned());
    validate_account_name(&account)?;
    let resolved_oauth = if chatgpt {
        if provider != Provider::OpenAiResponses {
            return Err(format!(
                "--chatgpt is only supported for openai / openai-responses, not {}",
                provider.as_str()
            ));
        }
        let Some(client_id) = client_id.as_deref() else {
            return Err("--chatgpt requires --client-id <id>".to_owned());
        };
        let resolved_auth_base = auth_base.as_deref().unwrap_or(OPENAI_AUTH_BASE_DEFAULT);
        validate_base_url(resolved_auth_base)
            .map_err(|error| format!("--auth-base is not a valid URL: {error}"))?;
        Some((client_id, resolved_auth_base))
    } else {
        None
    };
    let root = config_root()?;

    let (payload, mut callback_stream) = if let Some((client_id, resolved_auth_base)) =
        resolved_oauth
    {
        let (payload, stream) = login_chatgpt_oauth(client_id, resolved_auth_base)?;
        (payload, Some(stream))
    } else {
        let key = read_api_key_interactive(provider, &account)?;
        if key.is_empty() {
            return Err("API key is empty; provide a non-empty printable ASCII key".to_owned());
        }
        if !is_valid_bearer_token(&key) {
            return Err(
                "API key contains whitespace or non-printable characters; provide a printable ASCII key"
                    .to_owned(),
            );
        }
        (
            json!({
                "provider": provider.as_str(),
                "api_key": key,
            }),
            None,
        )
    };

    let save_result = save_account_payload(&root, &account, &payload);
    match save_result {
        Ok(()) => {
            if let Some(stream) = callback_stream.as_mut() {
                send_http_plain(stream, "200 OK", CALLBACK_OK_BODY);
            }
        }
        Err(error) => {
            if let Some(stream) = callback_stream.as_mut() {
                send_http_plain(
                    stream,
                    "500 Internal Server Error",
                    "Sign-in failed: could not save login.",
                );
            }
            return Err(error);
        }
    }
    println!(
        "smenos: saved login for account {account} ({})",
        provider.as_str()
    );
    Ok(())
}

fn classify_account_file(auth_path: &Path, now: u64) -> (&'static str, &'static str, &'static str) {
    let Some(bytes) = read_confined_account_auth_bytes(auth_path, AUTH_FILE_BYTES_MAX) else {
        return ("unknown", "api_key", "invalid");
    };
    let Ok(fields) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
        return ("unknown", "api_key", "invalid");
    };
    let (provider, kind, status) = classify_account_fields(&fields, now);
    (
        provider.map_or("unknown", Provider::as_str),
        kind.as_str(),
        status.as_str(),
    )
}

pub fn list() -> Result<(), String> {
    let accounts_dir = config_root()?.join(ACCOUNTS_DIR_NAME);
    let mut discovered: BTreeMap<String, PathBuf> = BTreeMap::new();
    match std::fs::read_dir(&accounts_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry
                    .map_err(|error| format!("cannot read {}: {error}", accounts_dir.display()))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !is_valid_account_name(&name) {
                    continue;
                }
                if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
                    discovered.insert(name, entry.path().join(AUTH_FILE_NAME));
                    continue;
                }
                let auth_path = entry.path().join(AUTH_FILE_NAME);
                if std::fs::symlink_metadata(&auth_path)
                    .is_ok_and(|meta| !meta.file_type().is_dir())
                {
                    discovered.insert(name, auth_path);
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!(
                "smenos: no accounts configured; run `smenos auth login <openai|anthropic|openrouter>` to sign in"
            );
            return Ok(());
        }
        Err(error) => return Err(format!("cannot read {}: {error}", accounts_dir.display())),
    }

    if discovered.is_empty() {
        eprintln!(
            "smenos: no accounts configured; run `smenos auth login <openai|anthropic|openrouter>` to sign in"
        );
        return Ok(());
    }

    let now = unix_seconds();
    for (account, auth_path) in discovered {
        let (provider, kind, status) = classify_account_file(&auth_path, now);
        println!("{account}\t{provider}\t{kind}\t{status}");
    }
    Ok(())
}

pub fn remove(account: &str) -> Result<(), String> {
    validate_account_name(account)?;
    let root = config_root()?;
    let target = root.join(ACCOUNTS_DIR_NAME).join(account);
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "account {account:?} does not exist at {}",
                target.display()
            ));
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", target.display())),
    };
    let lock = if meta.file_type().is_dir() {
        chmod_dir_nofollow(&target)?;
        let dir_fd = open_dir_nofollow(&target)?;
        let auth_path = target.join(AUTH_FILE_NAME);
        let lock_file = open_append_regular_in_dir_nofollow(
            &dir_fd,
            &target,
            &format!("{AUTH_FILE_NAME}.lock"),
        )?;
        lock_file
            .lock()
            .map_err(|error| format!("cannot lock {}.lock: {error}", auth_path.display()))?;
        Some(lock_file)
    } else {
        None
    };
    let result = remove_dir_all_safe(&target);
    drop(lock);
    result?;
    println!("smenos: removed account {account}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn must<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn spin_until(target: Instant, stop: &AtomicBool) -> bool {
        while Instant::now() < target {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            std::thread::yield_now();
        }
        !stop.load(Ordering::Relaxed)
    }

    #[test]
    fn read_callback_request_target_enforces_cumulative_deadline_and_exact_head_cap() {
        let listener = must(TcpListener::bind("127.0.0.1:0"), "bind loopback");
        let addr = must(listener.local_addr(), "local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_peer = Arc::clone(&stop);
        let peer = std::thread::spawn(move || {
            let mut client = must(TcpStream::connect(addr), "connect loopback");
            let payload = b"GET /auth/callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
            for &byte in payload {
                if !spin_until(Instant::now() + Duration::from_millis(12), &stop_peer) {
                    return;
                }
                if client.write_all(&[byte]).is_err() {
                    return;
                }
            }
        });
        let (mut server, _) = must(listener.accept(), "accept slowloris");
        let started = Instant::now();
        let target = read_callback_request_target(&mut server, Duration::from_millis(80));
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        drop(server);
        assert!(peer.join().is_ok());
        assert!(
            target.is_none(),
            "slowloris trickle must time out at cumulative deadline, got: {target:?}"
        );
        assert!(
            elapsed < Duration::from_millis(400),
            "slowloris read took too long: {elapsed:?}"
        );

        let listener2 = must(TcpListener::bind("127.0.0.1:0"), "bind loopback2");
        let addr2 = must(listener2.local_addr(), "local_addr2");
        let oversize = format!(
            "GET /auth/callback?code=c&state=s HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(CALLBACK_HEAD_BYTES_MAX + 500)
        );
        let peer2 = std::thread::spawn(move || {
            let mut client = must(TcpStream::connect(addr2), "connect oversize");
            let _ = client.write_all(oversize.as_bytes());
            let mut resp = String::new();
            let _ = client.take(4096).read_to_string(&mut resp);
            resp
        });
        let (mut server2, _) = must(listener2.accept(), "accept oversize");
        let res2 = read_callback_request_target(&mut server2, Duration::from_secs(2));
        drop(server2);
        let resp2 = match peer2.join() {
            Ok(resp) => resp,
            Err(_) => panic!("peer2 panicked"),
        };
        assert!(
            res2.is_none(),
            "oversized header ending in CRLFCRLF must be rejected with 431"
        );
        assert!(
            resp2.starts_with("HTTP/1.1 431 "),
            "expected 431 response, got: {resp2}"
        );
    }
}
