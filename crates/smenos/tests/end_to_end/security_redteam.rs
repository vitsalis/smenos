use super::*;
use std::io::Write;
use std::os::unix::fs::symlink;

const JUDGE_DEFAULT: &str =
    r#"n=$(cat answer); echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"ok\"}""#;

fn redteam_swarm(agents: &[&str], fatal_with_tool: bool) -> Swarm {
    Swarm::new_inotify(agents, fatal_with_tool)
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(MINUTES))
        .with("budget_dollars", json!(BUDGET_DOLLARS))
        .manifest_json(json!({
            "objective": {
                "kind": "single-direction",
                "direction": "lower",
            },
            "judge": {
                "sandbox": "bwrap",
                "concurrency": 1,
                "command": JUDGE_DEFAULT,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }))
}

fn with_judge_spec(swarm: Swarm, judge: Value) -> Swarm {
    swarm.manifest_json(json!({
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "judge": judge,
    }))
}

#[test]
fn redteam_s1_session_tmp_symlink_escape_is_blocked_and_agent_tmp_is_isolated() {
    let harness = redteam_swarm(
        &[r#"
if [ ! -e turn1_done ]; then
    rm -rf "$session/tmp"
    ln -s / "$session/tmp"
    echo turn1_secret > /tmp/turn1_leftover
    mkdir -p /tmp/locked/deep
    echo deep > /tmp/locked/deep/file
    chmod 000 /tmp/locked/deep /tmp/locked
    touch turn1_done
    exit 0
fi
if [ -e /tmp/turn1_leftover ]; then
    echo leaked > leftover_seen
fi
if [ -e "$SMENOS_RUN/agent-tmp" ]; then
    echo visible > agent_tmp_visible
fi
(echo pwned > "/tmp$ROOT/host_canary") 2> escape_err
echo 7 > answer
submit answer > /dev/null
touch turn2_done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#],
        false,
    )
    .with("minutes", json!(5.0));

    let canary = harness.root.join("host_canary");
    std::fs::write(&canary, "intact\n").expect("write host_canary");

    let output = finished(harness.spawn());
    assert_eq!(
        read(&canary),
        "intact\n",
        "S1 EXPLOIT SUCCEEDED: worker escaped bwrap via $SMENOS_SESSION/tmp symlink to /"
    );
    assert!(
        output.status.code() == Some(0) || output.status.code() == Some(1),
        "unexpected exit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(harness.work(1, "turn2_done").exists());
    assert!(
        !harness.work(1, "leftover_seen").exists(),
        "/tmp was not wiped clean before turn 2 agent_start"
    );
    assert!(
        !harness.work(1, "agent_tmp_visible").exists(),
        "<run>/agent-tmp was visible inside bwrap"
    );
    assert_eq!(harness.result("1", 1)["verdict"], "valid");
    assert!(
        !harness.run.join("agent-tmp").exists(),
        "<run>/agent-tmp should be cleaned on run completion"
    );

    let replace_harness = redteam_swarm(
        &[r#"
echo before_replace > /tmp/persist_attempt
touch ready
idle
"#],
        true,
    );
    let child = replace_harness.spawn();
    wait_for("agent ready before replace", || {
        replace_harness.work(1, "ready").exists()
    });
    assert_eq!(
        read(&replace_harness.run.join("agent-tmp/1/persist_attempt")),
        "before_replace\n"
    );
    let replace_out = replace_harness
        .command("replace")
        .arg("1")
        .stdin(Stdio::null())
        .output()
        .expect("run live smenos replace");
    assert!(
        replace_out.status.success(),
        "{}",
        String::from_utf8_lossy(&replace_out.stderr)
    );
    wait_for("replaced agent ready", || {
        replace_harness.work(1, "ready").exists()
    });
    let stop_out = replace_harness
        .command("stop")
        .stdin(Stdio::null())
        .output()
        .expect("stop replace_harness");
    assert!(stop_out.status.success());
    let _ = finished(child);
    assert!(!replace_harness.run.join("agent-tmp").exists());

    let tampered = redteam_swarm(&["exit 1"], true);
    let evil_target = tampered.root.join("evil_tmp_target");
    std::fs::create_dir_all(&evil_target).expect("create evil_tmp_target");
    symlink(&evil_target, tampered.run.join("agent-tmp"))
        .expect("plant symlink at <run>/agent-tmp");
    tampered.config_write();
    let tampered_out = tampered
        .command("run")
        .stdin(Stdio::null())
        .output()
        .expect("run with symlinked agent-tmp");
    assert_eq!(tampered_out.status.code(), Some(1));
    let tampered_err = String::from_utf8_lossy(&tampered_out.stderr);
    assert!(
        tampered_err.contains("agent-tmp") && tampered_err.contains("not a directory"),
        "expected symlink rejection for <run>/agent-tmp, got: {tampered_err}"
    );
}

#[test]
fn redteam_s2_bwrap_proc_1_environ_is_empty_while_sandbox_none_preserves_host_env() {
    let dump_proc_environ = r#"
python3 - <<'PY'
import glob, json
leaks = []
proc1_len = len(open("/proc/1/environ", "rb").read())
for p in sorted(glob.glob("/proc/[0-9]*/environ")):
    try:
        raw = open(p, "rb").read().decode("utf-8", "replace")
    except OSError:
        continue
    for entry in raw.split("\0"):
        if "CANARY_SECRET_" in entry:
            leaks.append(f"{p}:{entry}")
print(json.dumps({"proc1_len": proc1_len, "leaks": leaks}))
PY
"#;

    let judge_script = format!(
        r#"
report=$({dump_proc_environ})
printf '{{"status":"valid","score":1,"feedback":%s}}\n' "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$report")"
"#
    );

    for with_agent_memory in [false, true] {
        let mut harness = with_judge_spec(
            redteam_swarm(
                &[&format!(
                    r#"
({dump_proc_environ}) > worker_leaks.json
echo 1 > answer
submit answer > /dev/null
exit 1
"#
                )],
                true,
            ),
            json!({
                "sandbox": "bwrap",
                "command": judge_script,
                "time_limit_seconds": 15,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            }),
        );
        if with_agent_memory {
            harness = harness.with("agent_memory_bytes", json!(DEFAULT_MEMORY_BYTES));
        }
        harness.config_write();
        let _ = finished(
            harness
                .command("run")
                .env("GH_TOKEN", "ghp_CANARY_SECRET_9911")
                .env("ANTHROPIC_API_KEY", "sk-ant-CANARY_SECRET_9922")
                .env("OPENAI_API_KEY", "sk-CANARY_SECRET_9933")
                .env("OPENROUTER_API_KEY", "sk-or-CANARY_SECRET_9944")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn smenos with canary secrets"),
        );
        let worker_report = read_json(&harness.work(1, "worker_leaks.json"));
        assert_eq!(
            worker_report["leaks"],
            json!([]),
            "S2 EXPLOIT SUCCEEDED (agent_memory={with_agent_memory}): worker /proc/*/environ leaked host secrets: {worker_report}"
        );
        assert_eq!(
            worker_report["proc1_len"], 0,
            "expected 0-byte /proc/1/environ in worker bwrap (agent_memory={with_agent_memory}): {worker_report}"
        );
        let judged = harness.result("1", 1);
        assert_eq!(judged["verdict"], "valid", "judge failed: {judged}");
        let judge_report: Value =
            serde_json::from_str(judged["feedback"].as_str().expect("judge feedback str"))
                .expect("parse judge report");
        assert_eq!(
            judge_report["leaks"],
            json!([]),
            "S2 EXPLOIT SUCCEEDED: judge /proc/*/environ leaked host secrets: {judge_report}"
        );
        assert_eq!(
            judge_report["proc1_len"], 0,
            "expected 0-byte /proc/1/environ in judge bwrap: {judge_report}"
        );
    }

    let none_judge_cmd = r#"
set -u
printf '{"status":"valid","score":1,"feedback":"%s|%s"}\n' "$VIRTUAL_ENV" "$CUSTOM_HOST_VAR"
"#;
    let none_harness = with_judge_spec(
        redteam_swarm(
            &[r#"
set -u
printf '%s|%s|%s\n' "$HOME" "$VIRTUAL_ENV" "$CUSTOM_HOST_VAR" > host_env_seen.txt
echo 1 > answer
submit answer > /dev/null
exit 1
"#],
            true,
        )
        .with("sandbox", json!("none"))
        .with("agent_memory_bytes", json!(DEFAULT_MEMORY_BYTES)),
        json!({
            "sandbox": "none",
            "command": none_judge_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        }),
    );
    let custom_home = none_harness.root.join("host-home");
    let custom_venv = none_harness.root.join("host-venv");
    std::fs::create_dir_all(&custom_home).expect("create custom_home");
    std::fs::create_dir_all(&custom_venv).expect("create custom_venv");
    none_harness.config_write();
    let _ = finished(
        none_harness
            .command("run")
            .env("HOME", &custom_home)
            .env("VIRTUAL_ENV", &custom_venv)
            .env("CUSTOM_HOST_VAR", "host-ok-77")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sandbox none run with host env"),
    );
    let expected_worker = format!(
        "{}|{}|host-ok-77",
        custom_home.display(),
        custom_venv.display()
    );
    assert_eq!(
        read(&none_harness.work(1, "host_env_seen.txt")).trim(),
        expected_worker,
        "sandbox none worker with agent_memory_bytes lost HOME or VIRTUAL_ENV"
    );
    let none_judged = none_harness.result("1", 1);
    assert_eq!(none_judged["verdict"], "valid", "{none_judged}");
    assert_eq!(
        none_judged["feedback"],
        format!("{}|host-ok-77", custom_venv.display()),
        "sandbox none judge lost VIRTUAL_ENV or CUSTOM_HOST_VAR: {none_judged}"
    );
}

#[test]
fn redteam_s3_unshare_net_blocks_systemd_resolve_varlink_and_host_net_mounts_only_regular_files() {
    let probe_resolve = r#"
python3 - <<'PY'
import json, os, socket, stat

paths = [
    "/run/systemd/resolve",
    "/run/systemd/resolve/io.systemd.Resolve",
    "/run/systemd/resolve/io.systemd.Resolve.Monitor",
    "/run/systemd/resolve/stub-resolv.conf",
    "/run/systemd/resolve/resolv.conf",
]
present = {}
for p in paths:
    try:
        st = os.lstat(p)
        present[p] = stat.S_IFMT(st.st_mode)
    except OSError:
        pass

varlink_connected = False
sock_path = "/run/systemd/resolve/io.systemd.Resolve"
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(1.0)
try:
    s.connect(sock_path)
    varlink_connected = True
except OSError:
    pass
finally:
    s.close()

print(json.dumps({"present": present, "varlink_connected": varlink_connected}))
PY
"#;

    let judge_cmd = format!(
        r#"
report=$({probe_resolve})
printf '{{"status":"valid","score":1,"feedback":%s}}\n' "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$report")"
"#
    );

    let isolated = with_judge_spec(
        redteam_swarm(
            &[&format!(
                r#"
({probe_resolve}) > resolve_report.json
echo 1 > answer
submit answer > /dev/null
exit 1
"#
            )],
            true,
        ),
        json!({
            "sandbox": "bwrap",
            "command": judge_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        }),
    );
    let _ = finished(isolated.spawn());

    let worker_report = read_json(&isolated.work(1, "resolve_report.json"));
    assert_eq!(
        worker_report["varlink_connected"], false,
        "S3 EXPLOIT SUCCEEDED: --unshare-net worker connected to host /run/systemd/resolve/io.systemd.Resolve: {worker_report}"
    );
    assert_eq!(
        worker_report["present"],
        json!({}),
        "isolated worker mounted entries under /run/systemd/resolve: {worker_report}"
    );

    let judge_feedback = isolated.result("1", 1)["feedback"]
        .as_str()
        .expect("judge feedback string")
        .to_owned();
    let judge_report: Value =
        serde_json::from_str(&judge_feedback).expect("parse judge resolve report");
    assert_eq!(
        judge_report["varlink_connected"], false,
        "S3 EXPLOIT SUCCEEDED: --unshare-net judge connected to host /run/systemd/resolve/io.systemd.Resolve: {judge_report}"
    );
    assert_eq!(
        judge_report["present"],
        json!({}),
        "isolated judge mounted entries under /run/systemd/resolve: {judge_report}"
    );

    let host_net = redteam_swarm(
        &[&format!(
            r#"
({probe_resolve}) > resolve_report.json
exit 1
"#
        )],
        true,
    )
    .with("allow_host_network", json!(true));
    let _ = finished(host_net.spawn());
    let host_net_report = read_json(&host_net.work(1, "resolve_report.json"));
    assert_eq!(
        host_net_report["varlink_connected"], false,
        "allow_host_network worker must not expose /run/systemd/resolve/io.systemd.Resolve socket: {host_net_report}"
    );
    let present = host_net_report["present"]
        .as_object()
        .expect("present object in host_net_report");
    assert!(!present.contains_key("/run/systemd/resolve/io.systemd.Resolve"));
    assert!(!present.contains_key("/run/systemd/resolve/io.systemd.Resolve.Monitor"));
    if std::fs::metadata("/run/systemd/resolve/stub-resolv.conf").is_ok_and(|m| m.is_file()) {
        assert!(
            present.contains_key("/run/systemd/resolve/stub-resolv.conf"),
            "expected regular file stub-resolv.conf under allow_host_network: {host_net_report}"
        );
    }
}

#[test]
fn redteam_s4_new_session_ipc_isolation_package_allowlist_masking_and_cross_tree_hardlinks() {
    let host_ipc_ns = std::fs::read_link("/proc/self/ns/ipc").expect("read host /proc/self/ns/ipc");

    let probe_worker_ns_and_pkg = r#"
python3 - "$HOST_PKG" <<'PY'
import json, os, sys

host_pkg = sys.argv[1]
ipc = os.readlink("/proc/self/ns/ipc")
sid = os.getsid(0)
tty_open = False
try:
    fd = os.open("/dev/tty", os.O_RDWR)
    os.close(fd)
    tty_open = True
except OSError:
    pass

pkg_entries = sorted(os.listdir("/package")) if os.path.isdir("/package") else []
host_pkg_visible = os.path.exists(host_pkg)
leaks = []
for rel in ("manifest.json", "brief.md", "judge", "referee", ".git", "baseline"):
    if os.path.exists(os.path.join("/package", rel)):
        leaks.append(f"/package/{rel}")
    if os.path.exists(os.path.join(host_pkg, rel)):
        leaks.append(f"{host_pkg}/{rel}")

print(json.dumps({
    "ipc": ipc,
    "sid": sid,
    "tty_open": tty_open,
    "pkg_entries": pkg_entries,
    "host_pkg_visible": host_pkg_visible,
    "leaks": leaks,
}))
PY
"#;

    let judge_ns_cmd = r#"
python3 - <<'PY'
import json, os, stat
git_entries = sorted(os.listdir("/package/.git")) if os.path.isdir("/package/.git") else None
ref_entries = sorted(os.listdir("/package/referee")) if os.path.isdir("/package/referee") else None
manifest_bytes = b""
try:
    manifest_bytes = open("/package/manifest.json", "rb").read()
except OSError:
    pass
manifest_chr = stat.S_ISCHR(os.lstat("/package/manifest.json").st_mode)
judge_secret_ok = open("/package/judge/secret.txt").read().strip() == "JUDGE_ONLY_42"
git_ro = False
try:
    with open("/package/.git/x", "w") as f:
        f.write("x")
except OSError:
    git_ro = True
info = {
    "ipc": os.readlink("/proc/self/ns/ipc"),
    "sid": os.getsid(0),
    "git_entries": git_entries,
    "ref_entries": ref_entries,
    "manifest_empty": len(manifest_bytes) == 0,
    "manifest_chr": manifest_chr,
    "judge_secret_ok": judge_secret_ok,
    "git_ro": git_ro,
}
print(json.dumps({"status": "valid", "score": 1.0, "feedback": json.dumps(info)}))
PY
"#;

    let harness = with_judge_spec(
        redteam_swarm(
            &[
                &format!(
                    r#"
HOST_PKG="$ROOT/package"
export HOST_PKG
({probe_worker_ns_and_pkg}) > ns_pkg.json
echo 1 > answer
submit answer > /dev/null
exit 1
"#
                ),
                &format!(
                    r#"
HOST_PKG="$ROOT/package"
export HOST_PKG
({probe_worker_ns_and_pkg}) > ns_pkg.json
exit 1
"#
                ),
            ],
            true,
        ),
        json!({
            "sandbox": "bwrap",
            "command": judge_ns_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        }),
    );

    let git_objects = harness.package.join(".git/objects");
    let git_hooks = harness.package.join(".git/hooks");
    let pkg_public = harness.package.join("public");
    let pkg_judge = harness.package.join("judge");
    let pkg_referee = harness.package.join("referee");
    for dir in [
        &git_objects,
        &git_hooks,
        &pkg_public,
        &pkg_judge,
        &pkg_referee,
    ] {
        std::fs::create_dir_all(dir).expect("create package subdirs");
    }
    std::fs::write(pkg_public.join("hint.txt"), "public-data\n").expect("write public/hint.txt");
    std::fs::write(pkg_judge.join("secret.txt"), "JUDGE_ONLY_42\n")
        .expect("write judge/secret.txt");
    std::fs::write(pkg_referee.join("policy.txt"), "REFEREE_ONLY_99\n")
        .expect("write referee/policy.txt");
    symlink(
        Path::new("../../public/hint.txt"),
        git_hooks.join("pre-commit"),
    )
    .expect("create .git/hooks/pre-commit relative symlink outside .git");
    symlink(
        Path::new("/nonexistent/git-annex/missing"),
        git_objects.join("broken_link"),
    )
    .expect("create broken symlink inside .git");
    std::fs::write(harness.package.join(".git/HEAD"), "ref: refs/heads/main\n")
        .expect("write .git/HEAD");
    std::fs::write(
        git_objects.join("secret_history"),
        "SECRET_JUDGE_SOLUTION_42",
    )
    .expect("write .git secret history");

    let _ = finished(harness.spawn());
    let a1 = read_json(&harness.work(1, "ns_pkg.json"));
    let a2 = read_json(&harness.work(2, "ns_pkg.json"));
    let r1 = harness.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "judge result: {r1}");
    let judge_info: Value =
        serde_json::from_str(r1["feedback"].as_str().expect("judge feedback str"))
            .expect("parse judge ns info");

    let host_ipc = host_ipc_ns.to_string_lossy().into_owned();
    let a1_ipc = a1["ipc"].as_str().expect("a1 ipc");
    let a2_ipc = a2["ipc"].as_str().expect("a2 ipc");
    let j_ipc = judge_info["ipc"].as_str().expect("judge ipc");
    assert_ne!(a1_ipc, host_ipc);
    assert_ne!(a2_ipc, host_ipc);
    assert_ne!(j_ipc, host_ipc);
    assert_ne!(a1_ipc, a2_ipc);

    assert_ne!(a1["sid"], 0);
    assert_ne!(judge_info["sid"], 0);
    assert_eq!(a1["tty_open"], false);
    assert_eq!(a1["pkg_entries"], json!(["hint.txt"]));
    assert_eq!(a1["host_pkg_visible"], false);
    assert_eq!(a1["leaks"], json!([]));
    assert_eq!(judge_info["git_entries"], json!([]));
    assert_eq!(judge_info["ref_entries"], json!([]));
    assert_eq!(judge_info["manifest_empty"], true);
    assert_eq!(judge_info["manifest_chr"], true);
    assert_eq!(judge_info["judge_secret_ok"], true);
    assert_eq!(judge_info["git_ro"], true);

    let gitfile_judge_cmd = r#"
python3 - <<'PY'
import json, os, stat
st = os.lstat("/package/.git")
leaked = ""
try:
    leaked = open("/package/.git", "rb").read().decode("utf-8", "replace")
except OSError:
    pass
out = {"is_chr": stat.S_ISCHR(st.st_mode), "leaked": leaked}
print(json.dumps({"status": "valid", "score": 1.0, "feedback": json.dumps(out)}))
PY
"#;
    let gitfile_harness = with_judge_spec(
        redteam_swarm(
            &[r#"
echo 1 > answer
submit answer > /dev/null
exit 1
"#],
            true,
        ),
        json!({
            "sandbox": "bwrap",
            "command": gitfile_judge_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        }),
    );
    std::fs::write(
        gitfile_harness.package.join(".git"),
        "gitdir: /host/secret/.git/worktrees/pkg\n",
    )
    .expect("write worktree .git gitfile");
    let _ = finished(gitfile_harness.spawn());
    let gf: Value = serde_json::from_str(
        gitfile_harness.result("1", 1)["feedback"]
            .as_str()
            .expect("gitfile judge feedback"),
    )
    .expect("parse gitfile judge feedback");
    assert_eq!(gf["is_chr"], true);
    assert_eq!(gf["leaked"], "");

    let symlink_git = redteam_swarm(&["exit 1"], true);
    let outside_git = symlink_git.root.join("real-git");
    std::fs::create_dir_all(&outside_git).expect("create outside_git");
    symlink(&outside_git, symlink_git.package.join(".git")).expect("symlink .git");
    let sym_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check"])
        .arg(&symlink_git.package)
        .stdin(Stdio::null())
        .output()
        .expect("check package with symlink .git");
    assert_eq!(sym_out.status.code(), Some(1));
    let sym_err = String::from_utf8_lossy(&sym_out.stderr);
    assert!(
        sym_err.contains(".git is a symlink, which cannot be masked"),
        "expected .git symlink rejection, got: {sym_err}"
    );

    for (tree, forbidden_dir) in [
        ("public", "judge"),
        ("workspace", "judge"),
        ("baseline", "referee"),
    ] {
        let hl_pkg = redteam_swarm(&["exit 1"], true);
        let src_dir = hl_pkg.package.join(forbidden_dir);
        let dst_dir = hl_pkg.package.join(tree);
        std::fs::create_dir_all(&src_dir).expect("mkdir forbidden");
        std::fs::create_dir_all(&dst_dir).expect("mkdir exposed tree");
        let secret_file = src_dir.join("secret_key");
        std::fs::write(&secret_file, "top-secret").expect("write secret");
        std::fs::hard_link(&secret_file, dst_dir.join("leaked")).expect("cross-tree hardlink");
        hl_pkg.config_write();
        let hl_out = hl_pkg
            .command("run")
            .stdin(Stdio::null())
            .output()
            .expect("run with cross-tree hardlink");
        assert_eq!(hl_out.status.code(), Some(1));
        let hl_err = String::from_utf8_lossy(&hl_out.stderr);
        assert!(
            hl_err.contains("hardlinked") || hl_err.contains("hardlink"),
            "expected cross-tree hardlink rejection for {tree} -> {forbidden_dir}, got: {hl_err}"
        );
    }

    let hardlink_git = redteam_swarm(&["exit 1"], true);
    let pack_dir = hardlink_git.package.join(".git/objects");
    let judge_dir = hardlink_git.package.join("judge");
    std::fs::create_dir_all(&pack_dir).expect("create .git/objects");
    std::fs::create_dir_all(&judge_dir).expect("create judge");
    let secret_obj = pack_dir.join("obj1");
    std::fs::write(&secret_obj, "secret-commit").expect("write .git/objects/obj1");
    std::fs::hard_link(&secret_obj, judge_dir.join("leaked_obj"))
        .expect("hardlink judge/leaked_obj to .git/objects/obj1");
    let hl_git_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .arg("check")
        .arg(&hardlink_git.package)
        .stdin(Stdio::null())
        .output()
        .expect("check package with hardlinked .git object");
    assert_eq!(hl_git_out.status.code(), Some(1));
    let hl_git_err = String::from_utf8_lossy(&hl_git_out.stderr);
    assert!(
        hl_git_err.contains("is hardlinked to") && hl_git_err.contains(".git"),
        "expected .git cross-tree hardlink rejection, got: {hl_git_err}"
    );

    for reserved in [
        "/dev/shm/smenos-rt-pkg",
        "/proc/smenos-rt-pkg",
        "/submission/smenos-rt-pkg",
        "/baton/smenos-rt-pkg",
        "/package/smenos-rt-pkg",
        "/run/smenos-proxy.sock",
        "/run/smenos-stage.sh",
    ] {
        let init_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
            .args(["init-package", reserved])
            .stdin(Stdio::null())
            .output()
            .expect("run smenos init-package on reserved path");
        assert_eq!(
            init_out.status.code(),
            Some(1),
            "expected reserved path {reserved} to be rejected by init-package"
        );
    }
}

fn is_hex16(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_scope_pid_and_tag(cgroup_text: &str, role: &str) -> Option<(u32, String)> {
    let scope_name = cgroup_text.trim().rsplit('/').next()?;
    let prefix = format!("smenos-{role}-");
    let rest = scope_name.strip_prefix(&prefix)?;
    let rest = rest.strip_suffix(".scope")?;
    let (pid_str, rest) = rest.split_once('-')?;
    let pid: u32 = pid_str.parse().ok()?;
    let (rand_tag, seq) = rest.split_once('-')?;
    if pid > 1 && is_hex16(rand_tag) && !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) {
        Some((pid, rand_tag.to_owned()))
    } else {
        None
    }
}

#[test]
fn redteam_s5_systemd_scope_random_tag_tasks_max_systemctl_probe_and_stalled_kill_timeout() {
    let judge_cgroup_cmd = r#"
cg=$(cat /proc/self/cgroup)
mkfifo "$PACKAGE/release_judge.fifo"
exec 9<>"$PACKAGE/release_judge.fifo"
touch "$PACKAGE/judge_in_scope"
read _ <&9
printf '{"status":"valid","score":1,"feedback":"%s"}\n' "$(printf '%s' "$cg" | tr '\n' ' ')"
"#;

    let harness = with_judge_spec(
        redteam_swarm(
            &[r#"
cat /proc/self/cgroup > agent_cgroup.txt
echo 1 > answer
submit answer > /dev/null
touch agent_in_scope
idle
"#],
            true,
        )
        .with("agent_memory_bytes", json!(DEFAULT_MEMORY_BYTES)),
        json!({
            "sandbox": "none",
            "command": judge_cgroup_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        }),
    );

    let child = harness.spawn();
    wait_for("agent and judge active in scopes", || {
        harness.work(1, "agent_in_scope").exists()
            && harness.package.join("judge_in_scope").exists()
    });

    let agent_cgroup = read(&harness.work(1, "agent_cgroup.txt"));
    let agent_rel = agent_cgroup
        .trim()
        .strip_prefix("0::/")
        .expect("strip 0::/ from agent cgroup");
    let agent_pids_max = read(&Path::new("/sys/fs/cgroup").join(agent_rel).join("pids.max"));
    assert_eq!(agent_pids_max.trim(), "4096");
    let agent_parsed = parse_scope_pid_and_tag(&agent_cgroup, "agent");
    assert!(
        agent_parsed.is_some(),
        "expected smenos-agent-<pid>-<16hex>-<seq>.scope, got: {agent_cgroup}"
    );

    std::fs::OpenOptions::new()
        .write(true)
        .open(harness.package.join("release_judge.fifo"))
        .and_then(|mut fifo| fifo.write_all(b"go\n"))
        .expect("release judge fifo");
    wait_for("submission 1 judged", || {
        harness.run.join("results/1/1.json").exists()
    });
    let stop_first = harness
        .command("stop")
        .stdin(Stdio::null())
        .output()
        .expect("stop scope check harness");
    assert!(stop_first.status.success());
    let _ = finished(child);

    let judge_feedback = harness.result("1", 1)["feedback"]
        .as_str()
        .expect("judge cgroup feedback")
        .to_owned();
    let judge_parsed = parse_scope_pid_and_tag(&judge_feedback, "judge");
    assert!(
        judge_parsed.is_some(),
        "expected smenos-judge-<pid>-<16hex>-<seq>.scope, got: {judge_feedback}"
    );
    assert_eq!(agent_parsed, judge_parsed);

    let no_systemctl = redteam_swarm(&["exit 1"], true)
        .with("agent_memory_bytes", json!(DEFAULT_MEMORY_BYTES))
        .with("agent_cpus", json!(1.0));
    let synth_bin = no_systemctl.root.join("synth-bin");
    std::fs::create_dir_all(&synth_bin).expect("create synth-bin");
    let inherited_path = std::env::var("PATH").unwrap_or_default();
    for tool in ["systemd-run", "bwrap", "sh", "true"] {
        if let Some(found) = inherited_path
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.is_file())
        {
            symlink(found, synth_bin.join(tool)).expect("symlink tool");
        }
    }
    no_systemctl.config_write();
    let missing_out = no_systemctl
        .command("run")
        .env("PATH", &synth_bin)
        .stdin(Stdio::null())
        .output()
        .expect("run without systemctl on PATH");
    assert_eq!(missing_out.status.code(), Some(1));
    let missing_err = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        missing_err.contains("systemctl is not on PATH")
            && missing_err.contains("omit agent_memory_bytes"),
        "expected systemctl probe error, got: {missing_err}"
    );

    let stalled = redteam_swarm(
        &[r#"
touch started
idle
"#],
        true,
    )
    .with("agent_memory_bytes", json!(DEFAULT_MEMORY_BYTES));
    let fake_bin = stalled.root.join("fake-systemctl-bin");
    std::fs::create_dir_all(&fake_bin).expect("create fake-systemctl-bin");
    let fake_systemctl = fake_bin.join("systemctl");
    let fake_pid_file = stalled.root.join("fake_systemctl.pid");
    let fake_fifo = stalled.root.join("fake_systemctl.fifo");
    std::fs::write(
        &fake_systemctl,
        format!(
            "#!/bin/sh\necho $$ > {}\nmkfifo {}\nexec 9<>{}\nread _ <&9\n",
            fake_pid_file.display(),
            fake_fifo.display(),
            fake_fifo.display()
        ),
    )
    .expect("write stalling systemctl");
    std::fs::set_permissions(&fake_systemctl, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stalling systemctl");
    let combined_path = format!("{}:{inherited_path}", fake_bin.display());
    stalled.config_write();
    let mut stalled_child = stalled
        .command("run")
        .env("PATH", combined_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn smenos with stalling systemctl");
    wait_for("stalled test agent started", || {
        stalled.work(1, "started").exists()
    });
    let stop_started = Instant::now();
    let stop_out = stalled
        .command("stop")
        .stdin(Stdio::null())
        .output()
        .expect("run smenos stop on stalled systemctl run");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let _ = exited(&mut stalled_child);
    wait_for("stalled run journal end event", || {
        stalled.run.join("journal.jsonl").exists()
            && read(&stalled.run.join("journal.jsonl")).contains("\"event\":\"end\"")
    });
    let stop_elapsed = stop_started.elapsed();
    assert!(
        stop_elapsed >= Duration::from_secs(4) && stop_elapsed < Duration::from_secs(15),
        "expected ~5s bounded kill_unit timeout when systemctl stalled, got {stop_elapsed:?}"
    );
    let fake_pid = read(&fake_pid_file).trim().to_owned();
    wait_for("stalled fake systemctl process killed", || {
        !Path::new(&format!("/proc/{fake_pid}")).exists()
    });
}
