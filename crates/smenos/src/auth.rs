use crate::config::{Provider, clean_absolute_path};
use crate::fs_safe::remove_dir_all_safe;
use crate::proxy::validate_base_url;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, IsTerminal, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ACCOUNT_NAME_MAX_LEN: usize = 64;
pub const ACCOUNTS_DIR_NAME: &str = "accounts";
pub const AUTH_FILE_NAME: &str = "auth.json";
const OPENAI_AUTH_BASE_DEFAULT: &str = "https://auth.openai.com";
const OPENAI_REFRESH_RESOURCE: &str = "https://api.openai.com/v1";
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const CALLBACK_OK_BODY: &str = "Sign-in complete; you may close this tab.";
const OAUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const OAUTH_TOKEN_TIMEOUT: Duration = Duration::from_secs(60);
const CALLBACK_HEAD_BYTES_MAX: usize = 16 * 1024;
const LOGIN_USAGE: &str = "smenos auth login <openai|openai-responses|anthropic|openrouter> [--account <name>] [--chatgpt --client-id <id> [--auth-base <url>]]";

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

pub fn login_provider_arg(provider: Provider) -> &'static str {
    match provider {
        Provider::OpenAiResponses => "openai",
        Provider::Anthropic => "anthropic",
        Provider::OpenRouter => "openrouter",
    }
}

pub fn login_command_hint(provider: Provider, account: &str) -> String {
    if account == default_account_for_provider(provider) {
        format!("smenos auth login {}", login_provider_arg(provider))
    } else {
        format!(
            "smenos auth login {} --account {account}",
            login_provider_arg(provider)
        )
    }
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

pub fn home_dir() -> Result<PathBuf, String> {
    let raw = std::env::var("HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "HOME is not set; set HOME or SMENOS_CONFIG_DIR".to_owned())?;
    clean_absolute_path(Path::new(&raw), "HOME", false)?;
    Ok(normalize_clean_abs(Path::new(&raw)))
}

pub fn config_root() -> Result<PathBuf, String> {
    if let Ok(raw) = std::env::var("SMENOS_CONFIG_DIR")
        && !raw.is_empty()
    {
        clean_absolute_path(Path::new(&raw), "SMENOS_CONFIG_DIR", false)?;
        return Ok(normalize_clean_abs(Path::new(&raw)));
    }
    if let Ok(raw) = std::env::var("XDG_CONFIG_HOME")
        && !raw.is_empty()
    {
        clean_absolute_path(Path::new(&raw), "XDG_CONFIG_HOME", false)?;
        return Ok(normalize_clean_abs(Path::new(&raw)).join("smenos"));
    }
    Ok(home_dir()?.join(".config").join("smenos"))
}

pub fn resolve_account_auth_file(account: &str) -> Result<PathBuf, String> {
    validate_account_name(account)?;
    let root = config_root()?;
    let primary = root
        .join(ACCOUNTS_DIR_NAME)
        .join(account)
        .join(AUTH_FILE_NAME);
    if std::fs::symlink_metadata(&primary).is_ok() {
        return Ok(primary);
    }
    let legacy = root.join(account).join(AUTH_FILE_NAME);
    if std::fs::symlink_metadata(&legacy).is_ok() {
        return Ok(legacy);
    }
    Ok(primary)
}

fn unix_seconds() -> u64 {
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    since.as_secs()
}

fn is_valid_bearer_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    std::fs::set_permissions(path, Permissions::from_mode(PRIVATE_DIR_MODE))
        .map_err(|error| format!("cannot set permissions on {}: {error}", path.display()))
}

fn private_write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}", std::process::id()));
    let temporary = PathBuf::from(temporary);
    match std::fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot remove {}: {error}", temporary.display())),
    }
    let written = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" {
        return None;
    }
    match arg.split_once('=') {
        Some((flag, value)) => Some((flag, Some(value))),
        None => Some((arg, None)),
    }
}

fn take_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str, String> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(format!("{flag} requires a value"));
        }
        return Ok(value);
    }
    let Some(value) = args.get(*index) else {
        return Err(format!("{flag} requires a value"));
    };
    *index += 1;
    Ok(value.as_str())
}

fn parse_login_provider(raw: &str) -> Result<(Provider, &'static str), String> {
    match raw {
        "openai" | "openai-responses" => Ok((Provider::OpenAiResponses, "openai")),
        "anthropic" => Ok((Provider::Anthropic, "anthropic")),
        "openrouter" => Ok((Provider::OpenRouter, "openrouter")),
        _ => Err(format!(
            "unknown provider {raw:?}; use openai, openai-responses, anthropic or openrouter"
        )),
    }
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

fn read_callback_request_target(stream: &mut TcpStream) -> Result<Option<String>, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err("incomplete HTTP request on OAuth callback listener".to_owned());
            }
            Ok(count) => {
                buf.extend_from_slice(&chunk[..count]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    buf.truncate(end);
                    break;
                }
                if buf.len() > CALLBACK_HEAD_BYTES_MAX {
                    send_http_plain(
                        stream,
                        "431 Request Header Fields Too Large",
                        "Header too large.",
                    );
                    return Err("OAuth callback HTTP headers exceeded size limit".to_owned());
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(format!(
                    "failed reading OAuth callback HTTP request: {error}"
                ));
            }
        }
    }
    let head = std::str::from_utf8(&buf)
        .map_err(|_| "OAuth callback HTTP request was not valid UTF-8".to_owned())?;
    let Some(request_line) = head.lines().next() else {
        return Ok(None);
    };
    let parts: Vec<&str> = request_line.trim_end_matches('\r').split(' ').collect();
    let [method, target, _version] = parts.as_slice() else {
        send_http_plain(stream, "400 Bad Request", "Malformed request.");
        return Err("malformed HTTP request line on OAuth callback listener".to_owned());
    };
    if *method != "GET" {
        send_http_plain(stream, "405 Method Not Allowed", "Expected GET.");
        return Err(format!(
            "expected GET on OAuth callback, received {method:?}"
        ));
    }
    Ok(Some((*target).to_owned()))
}

fn wait_for_oauth_callback(listener: &TcpListener, expected_state: &str) -> Result<String, String> {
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
        let Some(target) = read_callback_request_target(&mut stream)? else {
            continue;
        };
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        if path != "/auth/callback" {
            send_http_plain(&mut stream, "404 Not Found", "Not found.");
            continue;
        }
        let params = match parse_query_params(query) {
            Ok(params) => params,
            Err(error) => {
                send_http_plain(&mut stream, "400 Bad Request", "Malformed callback query.");
                return Err(error);
            }
        };
        if params.get("state").map(String::as_str) != Some(expected_state) {
            send_http_plain(
                &mut stream,
                "400 Bad Request",
                "Sign-in failed: OAuth state mismatch.",
            );
            return Err("OAuth callback state did not match; try signing in again".to_owned());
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
            return Err("OAuth callback did not include an authorization code".to_owned());
        };
        send_http_plain(&mut stream, "200 OK", CALLBACK_OK_BODY);
        return Ok(code.clone());
    }
}

fn login_chatgpt_oauth(client_id: &str, auth_base: &str) -> Result<Value, String> {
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

    let code = wait_for_oauth_callback(&listener, &state)?;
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
    let response = http
        .post(&token_url)
        .send_form([
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", code_verifier.as_str()),
            ("resource", OPENAI_REFRESH_RESOURCE),
        ])
        .map_err(|error| format!("the OAuth token exchange at {token_url} failed: {error}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!(
            "the OAuth token exchange at {token_url} was refused with status {status}"
        ));
    }
    let wrong = || {
        format!(
            "the OAuth token exchange at {token_url} did not answer with access_token, refresh_token and expires_in"
        )
    };
    let body = response.into_body().read_to_string().map_err(|_| wrong())?;
    let answer: Value = serde_json::from_str(&body).map_err(|_| wrong())?;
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
    Ok(json!({
        "provider": Provider::OpenAiResponses.as_str(),
        "access_token": access_token,
        "refresh_token": refresh_token,
        "client_id": client_id,
        "expires_at": expires_at,
    }))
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
            return Err(format!("unexpected argument {arg:?}; use `{LOGIN_USAGE}`"));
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
                return Err(format!("unknown flag {flag:?}; use `{LOGIN_USAGE}`"));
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

    let payload = if chatgpt {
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
        login_chatgpt_oauth(client_id, resolved_auth_base)?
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
        json!({
            "provider": provider.as_str(),
            "api_key": key,
        })
    };

    let root = config_root()?;
    let accounts_dir = root.join(ACCOUNTS_DIR_NAME);
    let account_dir = accounts_dir.join(&account);
    ensure_private_dir(&root)?;
    ensure_private_dir(&accounts_dir)?;
    ensure_private_dir(&account_dir)?;
    let auth_path = account_dir.join(AUTH_FILE_NAME);
    let Ok(mut bytes) = serde_json::to_vec_pretty(&payload) else {
        unreachable!("login payload serializes to JSON");
    };
    bytes.push(b'\n');
    private_write_atomic(&auth_path, &bytes)?;
    println!(
        "smenos: saved login for account {account} ({})",
        provider.as_str()
    );
    Ok(())
}

fn infer_provider_from_name_or_fields(
    account: &str,
    fields: &Map<String, Value>,
) -> (Option<Provider>, bool) {
    if let Some(raw) = fields.get("provider") {
        return match serde_json::from_value::<Provider>(raw.clone()) {
            Ok(provider) => (Some(provider), true),
            Err(_) => (None, false),
        };
    }
    if account == "openai" || account.starts_with("openai-") || account.starts_with("openai_") {
        return (Some(Provider::OpenAiResponses), true);
    }
    if account == "anthropic"
        || account.starts_with("anthropic-")
        || account.starts_with("anthropic_")
        || account == "claude"
        || account.starts_with("claude-")
        || account.starts_with("claude_")
    {
        return (Some(Provider::Anthropic), true);
    }
    if account == "openrouter"
        || account.starts_with("openrouter-")
        || account.starts_with("openrouter_")
    {
        return (Some(Provider::OpenRouter), true);
    }
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_oauth && !fields.contains_key("api_key") {
        return (Some(Provider::OpenAiResponses), true);
    }
    (None, true)
}

fn classify_account_file(
    account: &str,
    auth_path: &Path,
    now: u64,
) -> (&'static str, &'static str, &'static str) {
    let Ok(bytes) = std::fs::read(auth_path) else {
        return ("unknown", "api_key", "invalid");
    };
    let Ok(fields) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
        return ("unknown", "api_key", "invalid");
    };
    let (provider, provider_valid) = infer_provider_from_name_or_fields(account, &fields);
    let provider_label = provider.map_or("unknown", Provider::as_str);
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_api_key && has_oauth {
        return (provider_label, "api_key", "invalid");
    }
    if has_api_key {
        if !provider_valid {
            return (provider_label, "api_key", "invalid");
        }
        let valid_key = fields
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(is_valid_bearer_token);
        if !valid_key {
            return (provider_label, "api_key", "invalid");
        }
        let status = match fields.get("expires_at") {
            None | Some(Value::Null) => "valid",
            Some(value) => match value.as_u64() {
                Some(exp) if exp <= now => "expired",
                Some(_) => "valid",
                None => "invalid",
            },
        };
        return (provider_label, "api_key", status);
    }
    if has_oauth {
        if !provider_valid || matches!(provider, Some(Provider::Anthropic | Provider::OpenRouter)) {
            return (provider_label, "oauth", "invalid");
        }
        let access_ok = fields
            .get("access_token")
            .and_then(Value::as_str)
            .is_some_and(is_valid_bearer_token);
        let refresh_ok = fields
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|val| !val.is_empty());
        let client_ok = fields
            .get("client_id")
            .and_then(Value::as_str)
            .is_some_and(|val| !val.is_empty());
        let Some(expires_at) = fields.get("expires_at").and_then(Value::as_u64) else {
            return (provider_label, "oauth", "invalid");
        };
        if !access_ok || !refresh_ok || !client_ok {
            return (provider_label, "oauth", "invalid");
        }
        let status = if expires_at <= now {
            "refreshable"
        } else {
            "valid"
        };
        return (provider_label, "oauth", status);
    }
    (provider_label, "api_key", "invalid")
}

pub fn list() -> Result<(), String> {
    let root = config_root()?;
    let mut discovered: BTreeMap<String, PathBuf> = BTreeMap::new();

    match std::fs::read_dir(&root) {
        Ok(entries) => {
            for entry in entries {
                let entry =
                    entry.map_err(|error| format!("cannot read {}: {error}", root.display()))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name == ACCOUNTS_DIR_NAME || !is_valid_account_name(&name) {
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
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot read {}: {error}", root.display())),
    }

    let accounts_dir = root.join(ACCOUNTS_DIR_NAME);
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
                let auth_path = entry.path().join(AUTH_FILE_NAME);
                if std::fs::symlink_metadata(&auth_path)
                    .is_ok_and(|meta| !meta.file_type().is_dir())
                {
                    discovered.insert(name, auth_path);
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot read {}: {error}", accounts_dir.display())),
    }

    let now = unix_seconds();
    for (account, auth_path) in discovered {
        let (provider, kind, status) = classify_account_file(&account, &auth_path, now);
        println!("{account}\t{provider}\t{kind}\t{status}");
    }
    Ok(())
}

pub fn remove(account: &str) -> Result<(), String> {
    validate_account_name(account)?;
    let root = config_root()?;
    let target = root.join(ACCOUNTS_DIR_NAME).join(account);
    match std::fs::symlink_metadata(&target) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "account {account:?} does not exist at {}",
                target.display()
            ));
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", target.display())),
    }
    remove_dir_all_safe(&target)?;
    println!("smenos: removed account {account}");
    Ok(())
}
