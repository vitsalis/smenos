use super::*;
use agent::auth::lock_auth_file;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};

fn clean_smenos_cmd(home: &Path, config_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", home)
        .env("SMENOS_CONFIG_DIR", config_dir);
    cmd
}

fn send_callback_request(addr: &str, request_line: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect callback");
    write!(stream, "{request_line} HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("write callback request");
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .expect("read callback response");
    resp
}

fn spawn_chatgpt_login(config_dir: &Path, auth_base: &str) -> (Child, String, String) {
    let mut child = clean_smenos_cmd(config_dir, config_dir)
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
        .spawn()
        .expect("spawn smenos auth login");
    let stderr = child.stderr.take().expect("stderr");
    let mut reader = BufReader::new(stderr);
    let url = loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read stderr");
        assert!(n > 0, "smenos auth login exited before printing URL");
        let trimmed = line.trim();
        if trimmed.starts_with("http://") {
            break trimmed.to_owned();
        }
    };
    child.stderr = Some(reader.into_inner());
    let params = parse_query_params(&url);
    let state = params.get("state").expect("state").clone();
    let redirect_uri = params.get("redirect_uri").expect("redirect_uri");
    let cb_addr = redirect_uri
        .strip_prefix("http://")
        .expect("http redirect")
        .split('/')
        .next()
        .expect("cb host:port")
        .to_owned();
    (child, state, cb_addr)
}

fn proc_locks_has_flock_waiter(pid: u32, lock_ino: u64) -> bool {
    let pid_str = pid.to_string();
    let ino_str = lock_ino.to_string();
    if let Ok(contents) = std::fs::read_to_string("/proc/locks") {
        return contents.lines().any(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            parts.len() >= 7
                && parts[1] == "->"
                && parts[2] == "FLOCK"
                && parts[5] == pid_str
                && parts[6].rsplit(':').next() == Some(ino_str.as_str())
        });
    }
    let has_open_inode = Command::new("/usr/sbin/lsof")
        .args(["-a", "-p", &pid_str, "-F", "i"])
        .output()
        .is_ok_and(|out| {
            let needle = format!("i{ino_str}");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line == needle)
        });
    if !has_open_inode {
        return false;
    }
    Command::new("/bin/ps")
        .args(["-o", "state=", "-p", &pid_str])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).trim().starts_with('S'))
}

fn assert_waits_for_lock<L>(
    mut child: Child,
    lock_path: &Path,
    held_lock: L,
    label: &str,
    check_locked: impl Fn(),
) {
    use std::os::unix::fs::MetadataExt;

    let pid = child.id();
    let lock_ino = std::fs::metadata(lock_path).expect("stat lock file").ino();
    let deadline = Instant::now() + STATE_WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("poll locked child") {
            drop(held_lock);
            panic!("{label} exited early with {status} instead of waiting for lock");
        }
        if proc_locks_has_flock_waiter(pid, lock_ino) {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            drop(held_lock);
            panic!("timed out waiting for {label} (pid {pid}) to block on flock");
        }
        pause_poll();
    }
    check_locked();
    drop(held_lock);
    let out = finished(child);
    assert!(
        out.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn oauth_callback_tolerates_preconnects_delays_200_until_exchange_and_aborts_on_denial() {
    let dir = TempDir::new("auth-hardening-oauth");
    let config_dir = dir.join("cfg");
    std::fs::create_dir_all(&config_dir).expect("create config_dir");

    let token_listener = TcpListener::bind("127.0.0.1:0").expect("bind token server");
    let token_addr = token_listener.local_addr().expect("token addr");
    let (exchange_hit_tx, exchange_hit_rx) = mpsc::channel::<()>();
    let (release_token_tx, release_token_rx) = mpsc::channel::<()>();
    let token_server = std::thread::spawn(move || {
        let (mut stream, _) = token_listener.accept().expect("accept token request");
        let _ = read_http_request(&stream).expect("read token request");
        exchange_hit_tx.send(()).expect("notify exchange hit");
        release_token_rx.recv().expect("wait token release");
        let payload = json!({
            "access_token": "at-hardened-ok",
            "refresh_token": "rt-hardened-ok",
            "expires_in": 3600,
        })
        .to_string();
        write_http_response(&mut stream, 200, "application/json", &payload);
    });

    let (login_child, state, cb_addr) =
        spawn_chatgpt_login(&config_dir, &format!("http://{token_addr}"));

    drop(TcpStream::connect(&cb_addr).expect("idle preconnect"));
    {
        let mut partial = TcpStream::connect(&cb_addr).expect("partial connect");
        partial
            .write_all(b"GET /auth/call")
            .expect("write partial request");
    }
    for (req_line, expected_status) in [
        ("POST /auth/callback", "HTTP/1.1 405 "),
        ("GET /favicon.ico", "HTTP/1.1 404 "),
        (
            "GET /auth/callback?code=stale&state=wrong-st",
            "HTTP/1.1 400 ",
        ),
    ] {
        let resp = send_callback_request(&cb_addr, req_line);
        assert!(resp.starts_with(expected_status), "{req_line}: {resp}");
    }

    let mut valid_cb = TcpStream::connect(&cb_addr).expect("valid callback connect");
    write!(
        valid_cb,
        "GET /auth/callback?code=good-code&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .expect("write valid callback");
    exchange_hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("token exchange started");
    valid_cb
        .set_read_timeout(Some(Duration::from_millis(80)))
        .expect("set short read timeout");
    let mut early_byte = [0_u8; 1];
    match valid_cb.read(&mut early_byte) {
        Err(err) => assert!(
            matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "unexpected error kind: {err}"
        ),
        Ok(n) => panic!("expected timeout before token release, read {n} bytes"),
    }
    valid_cb
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("restore read timeout");
    release_token_tx.send(()).expect("release token response");

    let mut final_resp = String::new();
    valid_cb
        .read_to_string(&mut final_resp)
        .expect("read final callback response");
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
    let out = login_child.wait_with_output().expect("wait login child");
    assert!(out.status.success());
    assert!(token_server.join().is_ok());

    let (fail_port, fail_seen) =
        spawn_http_server(|_req, _idx| (500, "text/plain", "boom".to_owned()));
    let (fail_child, fail_state, fail_cb_addr) =
        spawn_chatgpt_login(&config_dir, &format!("http://127.0.0.1:{fail_port}"));
    let fail_cb_resp = send_callback_request(
        &fail_cb_addr,
        &format!("GET /auth/callback?code=c2&state={fail_state}"),
    );
    assert!(
        fail_cb_resp.starts_with("HTTP/1.1 502 Bad Gateway\r\n")
            && fail_cb_resp.contains("Sign-in failed: token exchange was refused."),
        "{fail_cb_resp}"
    );
    let fail_out = fail_child.wait_with_output().expect("wait fail child");
    assert_eq!(fail_out.status.code(), Some(1));
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        fail_stderr.contains("was refused with status 500"),
        "{fail_stderr}"
    );
    assert_eq!(fail_seen.lock().expect("fail seen").len(), 1);

    let (deny_child, deny_state, deny_cb_addr) =
        spawn_chatgpt_login(&config_dir, &format!("http://127.0.0.1:{fail_port}"));
    let deny_resp = send_callback_request(
        &deny_cb_addr,
        &format!("GET /auth/callback?error=access_denied&state={deny_state}"),
    );
    assert!(deny_resp.starts_with("HTTP/1.1 400 "), "{deny_resp}");
    let deny_out = deny_child.wait_with_output().expect("wait deny child");
    assert_eq!(deny_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&deny_out.stderr).contains("OAuth authorization was refused"),
        "{}",
        String::from_utf8_lossy(&deny_out.stderr)
    );
}

#[test]
fn auth_list_rejects_symlinks_escaping_account_directory_and_allows_confined_symlinks() {
    let dir = TempDir::new("auth-hardening-symlinks");
    let config_dir = dir.join("cfg");
    let outside = dir.join("outside.json");
    write_json(
        &outside,
        &json!({
            "provider": "anthropic",
            "api_key": "sk-ant-outside-secret",
        }),
    );

    let escaped_dir = config_dir.join("accounts/escaped");
    std::fs::create_dir_all(&escaped_dir).expect("mkdir escaped");
    std::os::unix::fs::symlink(&outside, escaped_dir.join("auth.json")).expect("symlink escaped");

    let confined_dir = config_dir.join("accounts/confined");
    std::fs::create_dir_all(&confined_dir).expect("mkdir confined");
    write_json(
        &confined_dir.join("real.json"),
        &json!({
            "provider": "anthropic",
            "api_key": "sk-ant-confined-ok",
        }),
    );
    std::os::unix::fs::symlink(
        confined_dir.join("real.json"),
        confined_dir.join("auth.json"),
    )
    .expect("symlink confined");

    let out = clean_smenos_cmd(&config_dir, &config_dir)
        .args(["auth", "list"])
        .output()
        .expect("run smenos auth list");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout,
        "confined\tanthropic\tapi_key\tvalid\nescaped\tunknown\tapi_key\tinvalid\n"
    );
}

#[test]
fn auth_login_and_remove_wait_for_auth_file_lock() {
    let dir = TempDir::new("auth-hardening-locks");
    let config_dir = dir.join("cfg");
    let account_dir = config_dir.join("accounts/openai");
    std::fs::create_dir_all(&account_dir).expect("mkdir account_dir");
    let auth_path = account_dir.join("auth.json");
    let lock_path = account_dir.join("auth.json.lock");

    let held_lock = lock_auth_file(&auth_path).expect("acquire auth.json.lock");
    let mut login_child = clean_smenos_cmd(&config_dir, &config_dir)
        .args(["auth", "login", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn locked login");
    {
        let mut stdin = login_child.stdin.take().expect("stdin");
        stdin
            .write_all(b"sk-locked-save-key\n")
            .expect("write api key");
    }
    assert_waits_for_lock(login_child, &lock_path, held_lock, "auth login", || {
        assert!(!auth_path.exists());
    });
    assert!(auth_path.is_file());

    let held_remove_lock = lock_auth_file(&auth_path).expect("acquire remove lock");
    let remove_child = clean_smenos_cmd(&config_dir, &config_dir)
        .args(["auth", "remove", "openai"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn locked remove");
    assert_waits_for_lock(
        remove_child,
        &lock_path,
        held_remove_lock,
        "auth remove",
        || {
            assert!(account_dir.exists());
        },
    );
    assert!(!account_dir.exists());
}

#[test]
fn non_utf8_config_env_vars_fail_instead_of_falling_back() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new("auth-hardening-non-utf8-env");
    let home = dir.join("home");
    let default_acct = home.join(".config/smenos/accounts/openai");
    write_json(
        &default_acct.join("auth.json"),
        &json!({ "provider": "openai-responses", "api_key": "sk-default-home" }),
    );
    let bad_path = OsStr::from_bytes(b"/tmp/smenos-non-utf8-\xff-cfg");

    let smenos_cfg_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", &home)
        .env("SMENOS_CONFIG_DIR", bad_path)
        .args(["auth", "list"])
        .output()
        .expect("auth list with non-utf8 SMENOS_CONFIG_DIR");
    assert_eq!(smenos_cfg_out.status.code(), Some(1));
    let smenos_cfg_err = String::from_utf8_lossy(&smenos_cfg_out.stderr);
    assert!(
        smenos_cfg_err.contains("SMENOS_CONFIG_DIR") && smenos_cfg_err.contains("UTF-8"),
        "{smenos_cfg_err}"
    );
    assert!(
        !String::from_utf8_lossy(&smenos_cfg_out.stdout).contains("openai"),
        "must not fall back to HOME accounts"
    );

    let xdg_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", bad_path)
        .args(["auth", "remove", "openai"])
        .output()
        .expect("auth remove with non-utf8 XDG_CONFIG_HOME");
    assert_eq!(xdg_out.status.code(), Some(1));
    let xdg_err = String::from_utf8_lossy(&xdg_out.stderr);
    assert!(
        xdg_err.contains("XDG_CONFIG_HOME") && xdg_err.contains("UTF-8"),
        "{xdg_err}"
    );
    assert!(
        default_acct.join("auth.json").is_file(),
        "must not delete HOME account when XDG_CONFIG_HOME is non-UTF-8"
    );

    let home_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", bad_path)
        .args(["auth", "list"])
        .output()
        .expect("auth list with non-utf8 HOME");
    assert_eq!(home_out.status.code(), Some(1));
    let home_err = String::from_utf8_lossy(&home_out.stderr);
    assert!(
        home_err.contains("HOME") && home_err.contains("UTF-8"),
        "{home_err}"
    );
}

#[test]
fn auth_login_validates_config_root_before_reading_stdin_or_oauth() {
    let dir = TempDir::new("auth-hardening-early-config-root");
    let api_out = clean_smenos_cmd(dir.path(), Path::new("relative/cfg"))
        .args(["auth", "login", "openai"])
        .stdin(Stdio::null())
        .output()
        .expect("auth login api key with relative config dir");
    assert_eq!(api_out.status.code(), Some(1));
    let api_err = String::from_utf8_lossy(&api_out.stderr);
    assert!(
        api_err.contains("SMENOS_CONFIG_DIR") && api_err.contains("not absolute"),
        "expected config_root failure before reading stdin, got: {api_err}"
    );

    let oauth_out = clean_smenos_cmd(dir.path(), Path::new("relative/cfg"))
        .args([
            "auth",
            "login",
            "openai",
            "--chatgpt",
            "--client-id",
            "test-client",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("auth login chatgpt with relative config dir");
    assert_eq!(oauth_out.status.code(), Some(1));
    let oauth_err = String::from_utf8_lossy(&oauth_out.stderr);
    assert!(
        oauth_err.contains("SMENOS_CONFIG_DIR") && oauth_err.contains("not absolute"),
        "expected config_root failure before OAuth listener, got: {oauth_err}"
    );
}

#[test]
fn auth_login_tightens_dir_mode_and_auth_remove_rejects_symlink_lock() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("auth-hardening-private-dir");
    let config_dir = dir.join("cfg");
    let acct_dir = config_dir.join("accounts/openai");
    std::fs::create_dir_all(&acct_dir).expect("mkdir acct_dir");
    std::fs::set_permissions(&acct_dir, std::fs::Permissions::from_mode(0o755))
        .expect("chmod 755 acct_dir");
    let mut login_child = clean_smenos_cmd(dir.path(), &config_dir)
        .args(["auth", "login", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn login");
    login_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"sk-tighten-mode\n")
        .expect("write key");
    let login_out = login_child.wait_with_output().expect("wait login");
    assert!(
        login_out.status.success(),
        "{}",
        String::from_utf8_lossy(&login_out.stderr)
    );
    assert_eq!(
        std::fs::symlink_metadata(&acct_dir)
            .expect("meta acct_dir")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let outside_dir = dir.join("outside-target");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside");
    std::fs::set_permissions(&outside_dir, std::fs::Permissions::from_mode(0o755))
        .expect("chmod outside 755");
    let sym_acct = config_dir.join("accounts/sym-acct");
    symlink(&outside_dir, &sym_acct).expect("symlink sym-acct");
    let mut sym_login = clean_smenos_cmd(dir.path(), &config_dir)
        .args(["auth", "login", "openai", "--account", "sym-acct"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sym login");
    sym_login
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"sk-sym-acct\n")
        .expect("write sym key");
    let sym_out = sym_login.wait_with_output().expect("wait sym login");
    assert_eq!(sym_out.status.code(), Some(1));
    assert_eq!(
        std::fs::symlink_metadata(&outside_dir)
            .expect("meta outside")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    let lock_acct = config_dir.join("accounts/sym-lock");
    write_json(
        &lock_acct.join("auth.json"),
        &json!({ "provider": "openai-responses", "api_key": "sk-lock-test" }),
    );
    let victim = outside_dir.join("victim-lock");
    symlink(&victim, lock_acct.join("auth.json.lock")).expect("symlink lock");
    let rem_out = clean_smenos_cmd(dir.path(), &config_dir)
        .args(["auth", "remove", "sym-lock"])
        .output()
        .expect("remove sym-lock");
    assert_eq!(
        rem_out.status.code(),
        Some(1),
        "expected symlink lock rejection, stdout={} stderr={}",
        String::from_utf8_lossy(&rem_out.stdout),
        String::from_utf8_lossy(&rem_out.stderr)
    );
    assert!(
        !victim.exists(),
        "remove must not follow symlinked auth.json.lock outside account dir"
    );
}

#[test]
fn symlinked_account_dir_rejected_by_check_run_and_list() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("auth-hardening-symlink-acct-dir");
    let config_dir = dir.join("cfg");
    let accounts_dir = config_dir.join("accounts");
    std::fs::create_dir_all(&accounts_dir).expect("mkdir accounts");
    let outside_acct = dir.join("outside-acct");
    write_json(
        &outside_acct.join("auth.json"),
        &json!({ "provider": "openai-responses", "api_key": "sk-outside-dir" }),
    );
    symlink(&outside_acct, accounts_dir.join("openai")).expect("symlink accounts/openai");

    let pkg = dir.join("pkg");
    let run = dir.join("run");
    std::fs::create_dir_all(pkg.join("judge")).expect("mkdir pkg");
    std::fs::create_dir_all(&run).expect("mkdir run");
    write_bytes(&pkg.join("brief.md"), b"Solve.\n");
    write_json(
        &pkg.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "echo '{\"status\":\"valid\",\"score\":1}'",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES
            }
        }),
    );
    write_json(
        &run.join("config.json"),
        &json!({
            "package": pkg,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 5.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let list_out = clean_smenos_cmd(dir.path(), &config_dir)
        .args(["auth", "list"])
        .output()
        .expect("auth list symlinked account dir");
    assert!(list_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&list_out.stdout),
        "openai\tunknown\tapi_key\tinvalid\n"
    );

    let check_out = clean_smenos_cmd(dir.path(), &config_dir)
        .args(["check", "--json"])
        .arg(&run)
        .output()
        .expect("check run with symlinked account dir");
    assert!(check_out.status.success());
    let report: Value = serde_json::from_slice(&check_out.stdout).expect("parse check json");
    let warnings = report["warnings"].as_array().expect("warnings array");
    assert!(
        warnings
            .iter()
            .filter_map(|w| w.as_str())
            .any(|w| w.contains("not a directory")),
        "expected symlinked account dir warning in check, got: {warnings:?}"
    );

    let run_out = clean_smenos_cmd(dir.path(), &config_dir)
        .arg("run")
        .arg(&run)
        .output()
        .expect("run with symlinked account dir");
    assert_eq!(run_out.status.code(), Some(1));
    let run_err = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_err.contains("not a directory"),
        "expected symlinked account dir rejection in run, got: {run_err}"
    );
}
