use agent::auth::lock_auth_file;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn must<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn some<T>(option: Option<T>, context: &str) -> T {
    match option {
        Some(value) => value,
        None => panic!("{context}"),
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_temp_dir(label: &str) -> TempDir {
    let base = must(
        Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
        "canonical target tmpdir",
    );
    let path = base.join(format!(
        "smenos-auth-hardening-{label}-{}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    must(std::fs::create_dir_all(&path), "create temp dir");
    TempDir(path)
}

fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = must(std::str::from_utf8(&bytes[i + 1..i + 3]), "ascii hex");
            let val = must(u8::from_str_radix(hex, 16), "valid hex");
            out.push(val);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    must(String::from_utf8(out), "utf8 query param")
}

fn parse_authorize_params(url: &str) -> BTreeMap<String, String> {
    let (_, query) = some(url.split_once('?'), "authorize query");
    let mut map = BTreeMap::new();
    for pair in query.split('&') {
        let (k, v) = some(pair.split_once('='), "query kv");
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn spawn_chatgpt_login(config_dir: &Path, auth_base: &str) -> (Child, String) {
    let mut child = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env_clear()
            .env("PATH", some(std::env::var_os("PATH"), "PATH"))
            .env("HOME", config_dir)
            .env("SMENOS_CONFIG_DIR", config_dir)
            .args([
                "auth",
                "login",
                "openai",
                "--account",
                "chatgpt-hardened",
                "--chatgpt",
                "--client-id",
                "client-hardened",
                "--auth-base",
                auth_base,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn smenos auth login",
    );
    let stderr = some(child.stderr.take(), "stderr");
    let mut reader = BufReader::new(stderr);
    let url = loop {
        let mut line = String::new();
        let n = must(reader.read_line(&mut line), "read stderr");
        assert!(n > 0, "smenos auth login exited before printing URL");
        let trimmed = line.trim();
        if trimmed.starts_with("http://") {
            break trimmed.to_owned();
        }
    };
    child.stderr = Some(reader.into_inner());
    (child, url)
}

#[test]
fn oauth_callback_tolerates_preconnects_delays_200_until_exchange_and_aborts_on_denial() {
    let dir = make_temp_dir("oauth");
    let config_dir = dir.0.join("cfg");
    must(std::fs::create_dir_all(&config_dir), "create config_dir");

    let token_listener = must(TcpListener::bind("127.0.0.1:0"), "bind token server");
    let token_addr = must(token_listener.local_addr(), "token addr");
    let (exchange_hit_tx, exchange_hit_rx) = mpsc::channel::<()>();
    let (release_token_tx, release_token_rx) = mpsc::channel::<()>();
    let token_server = std::thread::spawn(move || {
        let (mut stream, _) = must(token_listener.accept(), "accept token request");
        let mut reader = BufReader::new(must(stream.try_clone(), "clone stream"));
        let mut content_len: usize = 0;
        loop {
            let mut line = String::new();
            if must(reader.read_line(&mut line), "read header") == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_len = val.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0_u8; content_len];
        must(reader.read_exact(&mut body), "read token body");
        must(exchange_hit_tx.send(()), "notify exchange hit");
        must(release_token_rx.recv(), "wait token release");
        let payload = json!({
            "access_token": "at-hardened-ok",
            "refresh_token": "rt-hardened-ok",
            "expires_in": 3600,
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        must(stream.write_all(resp.as_bytes()), "write token response");
    });

    let (login_child, authorize_url) =
        spawn_chatgpt_login(&config_dir, &format!("http://{token_addr}"));
    let params = parse_authorize_params(&authorize_url);
    let state = some(params.get("state"), "state").clone();
    let redirect_uri = some(params.get("redirect_uri"), "redirect_uri");
    let stripped = some(redirect_uri.strip_prefix("http://"), "http redirect");
    let cb_addr = some(stripped.split('/').next(), "cb host:port").to_owned();

    drop(must(TcpStream::connect(&cb_addr), "idle preconnect"));
    {
        let mut partial = must(TcpStream::connect(&cb_addr), "partial connect");
        must(
            partial.write_all(b"GET /auth/call"),
            "write partial request",
        );
    }
    {
        let mut post = must(TcpStream::connect(&cb_addr), "post connect");
        must(
            post.write_all(b"POST /auth/callback HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            "write post",
        );
        let mut resp = String::new();
        let _ = post.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 405 "), "{resp}");
    }
    {
        let mut fav = must(TcpStream::connect(&cb_addr), "favicon connect");
        must(
            fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            "write favicon",
        );
        let mut resp = String::new();
        let _ = fav.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 404 "), "{resp}");
    }
    {
        let mut wrong_state = must(TcpStream::connect(&cb_addr), "wrong state connect");
        must(
            wrong_state.write_all(
                b"GET /auth/callback?code=stale&state=wrong-st HTTP/1.1\r\nHost: localhost\r\n\r\n",
            ),
            "write wrong state",
        );
        let mut resp = String::new();
        let _ = wrong_state.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 400 "), "{resp}");
    }

    let mut valid_cb = must(TcpStream::connect(&cb_addr), "valid callback connect");
    must(
        write!(
            valid_cb,
            "GET /auth/callback?code=good-code&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ),
        "write valid callback",
    );
    must(
        exchange_hit_rx.recv_timeout(Duration::from_secs(5)),
        "token exchange started",
    );
    must(
        valid_cb.set_read_timeout(Some(Duration::from_millis(80))),
        "set short read timeout",
    );
    let mut early_byte = [0_u8; 1];
    match valid_cb.read(&mut early_byte) {
        Err(err) => assert!(
            matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "unexpected error kind: {err}"
        ),
        Ok(n) => panic!("expected timeout before token release, read {n} bytes"),
    }
    must(
        valid_cb.set_read_timeout(Some(Duration::from_secs(5))),
        "restore read timeout",
    );
    must(release_token_tx.send(()), "release token response");

    let mut final_resp = String::new();
    must(
        valid_cb.read_to_string(&mut final_resp),
        "read final callback response",
    );
    assert!(
        final_resp.starts_with("HTTP/1.1 200 OK\r\n"),
        "{final_resp}"
    );
    assert!(
        final_resp.ends_with("Sign-in complete; you may close this tab."),
        "{final_resp}"
    );
    assert!(
        config_dir
            .join("accounts/chatgpt-hardened/auth.json")
            .is_file()
    );
    let out = must(login_child.wait_with_output(), "wait login child");
    assert!(out.status.success());
    assert!(token_server.join().is_ok());

    let fail_listener = must(TcpListener::bind("127.0.0.1:0"), "bind fail server");
    let fail_addr = must(fail_listener.local_addr(), "fail addr");
    let fail_server = std::thread::spawn(move || {
        let (mut stream, _) = must(fail_listener.accept(), "accept fail request");
        let mut buf = [0_u8; 1024];
        let _ = stream.read(&mut buf);
        must(
            stream.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom",
            ),
            "write 500",
        );
    });
    let (fail_child, fail_url) = spawn_chatgpt_login(&config_dir, &format!("http://{fail_addr}"));
    let fail_params = parse_authorize_params(&fail_url);
    let fail_state = some(fail_params.get("state"), "fail state");
    let fail_redir = some(fail_params.get("redirect_uri"), "redirect_uri");
    let fail_cb_addr = some(
        some(fail_redir.strip_prefix("http://"), "http")
            .split('/')
            .next(),
        "addr",
    );
    let mut fail_cb = must(TcpStream::connect(fail_cb_addr), "connect fail cb");
    must(
        write!(
            fail_cb,
            "GET /auth/callback?code=c2&state={fail_state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ),
        "write fail cb",
    );
    let mut fail_cb_resp = String::new();
    must(
        fail_cb.read_to_string(&mut fail_cb_resp),
        "read fail cb resp",
    );
    assert!(
        fail_cb_resp.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
        "{fail_cb_resp}"
    );
    let fail_out = must(fail_child.wait_with_output(), "wait fail child");
    assert_eq!(fail_out.status.code(), Some(1));
    assert!(fail_server.join().is_ok());

    let (deny_child, deny_url) = spawn_chatgpt_login(&config_dir, &format!("http://{fail_addr}"));
    let deny_params = parse_authorize_params(&deny_url);
    let deny_state = some(deny_params.get("state"), "deny state");
    let deny_redir = some(deny_params.get("redirect_uri"), "redirect_uri");
    let deny_cb_addr = some(
        some(deny_redir.strip_prefix("http://"), "http")
            .split('/')
            .next(),
        "addr",
    );
    let mut deny_cb = must(TcpStream::connect(deny_cb_addr), "connect deny cb");
    must(
        write!(
            deny_cb,
            "GET /auth/callback?error=access_denied&state={deny_state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ),
        "write deny cb",
    );
    let mut deny_resp = String::new();
    let _ = deny_cb.read_to_string(&mut deny_resp);
    assert!(deny_resp.starts_with("HTTP/1.1 400 "), "{deny_resp}");
    let deny_out = must(deny_child.wait_with_output(), "wait deny child");
    assert_eq!(deny_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&deny_out.stderr).contains("OAuth authorization was refused"),
        "{}",
        String::from_utf8_lossy(&deny_out.stderr)
    );
}

#[test]
fn auth_list_rejects_symlinks_escaping_account_directory_and_allows_confined_symlinks() {
    let dir = make_temp_dir("symlinks");
    let config_dir = dir.0.join("cfg");
    let outside = dir.0.join("outside.json");
    must(
        std::fs::write(
            &outside,
            json!({
                "provider": "anthropic",
                "api_key": "sk-ant-outside-secret",
            })
            .to_string(),
        ),
        "write outside",
    );

    let escaped_dir = config_dir.join("accounts/escaped");
    must(std::fs::create_dir_all(&escaped_dir), "mkdir escaped");
    must(
        std::os::unix::fs::symlink(&outside, escaped_dir.join("auth.json")),
        "symlink escaped",
    );

    let confined_dir = config_dir.join("accounts/confined");
    must(std::fs::create_dir_all(&confined_dir), "mkdir confined");
    must(
        std::fs::write(
            confined_dir.join("real.json"),
            json!({
                "provider": "anthropic",
                "api_key": "sk-ant-confined-ok",
            })
            .to_string(),
        ),
        "write confined",
    );
    must(
        std::os::unix::fs::symlink(
            confined_dir.join("real.json"),
            confined_dir.join("auth.json"),
        ),
        "symlink confined",
    );

    let out = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env_clear()
            .env("PATH", some(std::env::var_os("PATH"), "PATH"))
            .env("HOME", &config_dir)
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .args(["auth", "list"])
            .output(),
        "run smenos auth list",
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("sk-ant-outside-secret"), "{stdout}");
    assert_eq!(
        stdout,
        "confined\tanthropic\tapi_key\tvalid\nescaped\tunknown\tapi_key\tinvalid\n"
    );
}

#[test]
fn auth_login_and_remove_wait_for_auth_file_lock() {
    let dir = make_temp_dir("locks");
    let config_dir = dir.0.join("cfg");
    let account_dir = config_dir.join("accounts/openai");
    must(std::fs::create_dir_all(&account_dir), "mkdir account_dir");
    let auth_path = account_dir.join("auth.json");

    let held_lock = must(lock_auth_file(&auth_path), "acquire auth.json.lock");
    let mut login_child = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env_clear()
            .env("PATH", some(std::env::var_os("PATH"), "PATH"))
            .env("HOME", &config_dir)
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .args(["auth", "login", "openai"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn locked login",
    );
    {
        let mut stdin = some(login_child.stdin.take(), "stdin");
        must(stdin.write_all(b"sk-locked-save-key\n"), "write api key");
    }
    let (save_tx, save_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let out = must(login_child.wait_with_output(), "wait login");
        let _ = save_tx.send(out);
    });
    assert_eq!(
        save_rx.recv_timeout(Duration::from_millis(80)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(!auth_path.exists());
    drop(held_lock);
    let login_out = must(
        save_rx.recv_timeout(Duration::from_secs(5)),
        "login finished after unlock",
    );
    assert!(
        login_out.status.success(),
        "{}",
        String::from_utf8_lossy(&login_out.stderr)
    );
    assert!(auth_path.is_file());
    assert!(waiter.join().is_ok());

    let held_remove_lock = must(lock_auth_file(&auth_path), "acquire remove lock");
    let remove_child = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env_clear()
            .env("PATH", some(std::env::var_os("PATH"), "PATH"))
            .env("HOME", &config_dir)
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .args(["auth", "remove", "openai"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn locked remove",
    );
    let (rem_tx, rem_rx) = mpsc::channel();
    let rem_waiter = std::thread::spawn(move || {
        let out = must(remove_child.wait_with_output(), "wait remove");
        let _ = rem_tx.send(out);
    });
    assert_eq!(
        rem_rx.recv_timeout(Duration::from_millis(80)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(account_dir.exists());
    drop(held_remove_lock);
    let rem_out = must(
        rem_rx.recv_timeout(Duration::from_secs(5)),
        "remove finished after unlock",
    );
    assert!(
        rem_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rem_out.stderr)
    );
    assert!(!account_dir.exists());
    assert!(rem_waiter.join().is_ok());
}
