use super::*;

#[test]
fn status_detects_crashed_supervisor_while_preserving_live_and_ended_states() {
    let swarm = Swarm::new(&[r#"
echo "$$" > "$ROOT/agent-pid"
now=$(date +%s)
printf '{"event":"model","at":%s,"turn":1,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0,"seconds":1}\n' "$now" >> "$session/journal.jsonl"
echo 'hold drain1 1' > answer
submit answer > number
exec sleep 100000
"#]);
    swarm.config_write();
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .env("SMENOS_TEST_AGENT_PROGRAM", swarm.root.join("agent.sh"))
        .args(["supervise", "run"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start supervisor");
    wait_for("submission accepted and judge gated", || {
        swarm.work(1, "number").exists()
            && read(&swarm.work(1, "number")) == "1\n"
            && swarm.package.join("started-drain1").exists()
    });

    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nspend\t$1.00 / $10.00\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\nsubmissions\t0 (1 pending)\n"),
        "{live_status}"
    );
    assert!(
        live_status.ends_with("1\t-\tmodel-under-test\trunning\t1\t$1.00\t0\t0\t-\t0m\t-\n"),
        "{live_status}"
    );

    signal(&supervisor, "KILL");
    exited(&mut supervisor);
    let killed_agent = Command::new("kill")
        .args(["-s", "KILL", read(&swarm.root.join("agent-pid")).trim()])
        .status()
        .expect("kill agent");
    assert!(killed_agent.success());
    assert!(swarm.events_named("end").is_empty());

    let crashed_status = swarm.status();
    assert!(
        crashed_status.starts_with("run\tcrashed\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nspend\t$1.00 / $10.00\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nsubmissions\t0 (1 pending)\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.ends_with("1\t-\tmodel-under-test\tstopped\t1\t$1.00\t0\t0\t-\t-\t-\n"),
        "{crashed_status}"
    );

    let mut entries_before: Vec<String> = std::fs::read_dir(&swarm.run)
        .expect("read run dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries_before.sort();
    std::fs::set_permissions(&swarm.run, std::fs::Permissions::from_mode(0o555))
        .expect("make run dir read-only");
    let ro_status = swarm.status();
    std::fs::set_permissions(&swarm.run, std::fs::Permissions::from_mode(0o755))
        .expect("restore run dir permissions");
    assert!(ro_status.starts_with("run\tcrashed\n"), "{ro_status}");
    let mut entries_after: Vec<String> = std::fs::read_dir(&swarm.run)
        .expect("read run dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries_after.sort();
    assert_eq!(entries_before, entries_after);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let rewritten: Vec<String> = swarm
        .events()
        .into_iter()
        .map(|mut event| {
            let ts = if event["event"] == "start" {
                event["ends_at"] = json!(now - 540);
                now - 600
            } else {
                now - 540
            };
            event["at"] = json!(ts);
            event.to_string()
        })
        .collect();
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!("{}\n", rewritten.join("\n")),
    )
    .expect("rewrite timestamps");
    let frozen_status = swarm.status();
    assert!(
        frozen_status.starts_with("run\tcrashed\n"),
        "{frozen_status}"
    );
    assert!(
        frozen_status.contains("\ntime\t1.0 / 1.0 min\n"),
        "crashed run time must freeze at last event rather than wall clock: {frozen_status}"
    );

    let held_lock = std::fs::File::open(&swarm.run).expect("open run dir");
    held_lock.try_lock().expect("lock run dir");
    let locked_status = swarm.status();
    assert!(
        locked_status.starts_with("run\trunning\n"),
        "held supervisor lock must report running: {locked_status}"
    );
    drop(held_lock);
    assert!(swarm.status().starts_with("run\tcrashed\n"));

    std::fs::remove_file(swarm.package.join("started-drain1")).expect("reset started-drain1");
    let mut drain_supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["supervise", "drain"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start drain supervisor");
    wait_for("drain started and gated judge", || {
        swarm.events_named("start").len() == 2 && swarm.package.join("started-drain1").exists()
    });
    let live_drain = swarm.status();
    assert!(live_drain.starts_with("run\tdraining\n"), "{live_drain}");

    signal(&drain_supervisor, "KILL");
    exited(&mut drain_supervisor);
    let crashed_drain = swarm.status();
    assert!(
        crashed_drain.starts_with("run\tcrashed\n"),
        "{crashed_drain}"
    );
    assert!(
        crashed_drain.contains("\nsubmissions\t0 (1 pending)\n"),
        "{crashed_drain}"
    );
    assert!(
        crashed_drain.ends_with("1\t-\tmodel-under-test\tstopped\t1\t$1.00\t0\t0\t-\t-\t-\n"),
        "{crashed_drain}"
    );

    std::fs::write(swarm.package.join("open-drain1"), "").expect("open gate");
    let drained = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("finish drain");
    assert!(
        drained.status.success(),
        "{}",
        String::from_utf8_lossy(&drained.stderr)
    );
    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: drained\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nsubmissions\t1\n"),
        "{final_status}"
    );
}

#[test]
fn invalid_judgments_forbid_withdraws_and_never_withdraw() {
    let swarm = Swarm::new(&[r#"
for payload in \
    '{"valid":true,"dedup_key":"bug/alpha","notes":"first"}' \
    '{"valid":true,"dedup_key":"bug/beta","notes":"second"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":[],"notes":"refusal with empty withdraws"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":[],"notes":"invalid_submission with empty withdraws"}' \
    '{"valid":false,"failure_reason":"rejected","withdraws":[],"notes":"rejected with empty withdraws"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":[1],"notes":"refusal attempting withdraw"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":[1],"notes":"invalid_submission attempting withdraw"}' \
    '{"valid":false,"failure_reason":"rejected","withdraws":[1],"notes":"rejected attempting withdraw"}' \
    '{"valid":false,"withdraws":[2],"notes":"default rejected attempting withdraw"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":7,"notes":"refusal malformed withdraws"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":"bad","notes":"invalid_submission malformed withdraws"}' \
    '{"valid":true,"dedup_key":"bug/beta","withdraws":[2],"notes":"valid supersedes 2"}'; do
    printf '%s\n' "$payload" > answer
    s=$(submit answer) || exit 2
    await judged "$s"
done
exit 1
"#])
    .judge_collection();

    swarm.ended("agents_ended");

    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "withdrawn");
    assert_eq!(swarm.result("1", 2)["withdrawn_by"], 12);

    assert_eq!(swarm.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 3)["failure_reason"], "judge_refusal");
    assert_eq!(swarm.result("1", 4)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 4)["failure_reason"], "invalid_submission");
    assert_eq!(swarm.result("1", 5)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 5)["failure_reason"], "rejected");

    for number in 6..=11 {
        let res = swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "result {number}: {res}");
        assert_eq!(
            res["failure_reason"], "judge_error",
            "result {number} must be rejected as judge_error, not withdraw or invalid_withdrawal: {res}"
        );
        assert!(
            invalid_notes(&res).contains("withdraws"),
            "result {number} notes should explain withdraws rejection: {res}"
        );
    }

    assert_eq!(swarm.result("1", 12)["verdict"], "valid");

    let withdrawn_events = swarm.events_named("withdrawn");
    assert_eq!(withdrawn_events.len(), 1, "{withdrawn_events:?}");
    assert_eq!(withdrawn_events[0]["number"], 2);
    assert_eq!(withdrawn_events[0]["withdrawn_by"], 12);
}

#[test]
fn under_bwrap_standard_spool_resists_retained_dirfd_mkdirat_dos_and_symlink_chmod_race() {
    let swarm = Swarm::new(&[r#"
victim=$(cat "$PACKAGE/victim_path")
python3 - "$SMENOS_RUN/submit/1" "$victim" <<'PY'
import os, sys, threading, time

spool, victim = sys.argv[1], sys.argv[2]

def start_mkdir_storm(dirfd, stop_event):
    i = 0
    while not stop_event.is_set():
        try:
            os.mkdir(f"d{i}", 0o700, dir_fd=dirfd)
        except OSError:
            pass
        i += 1

def run_dos(name, payload):
    tmp = os.path.join(spool, name + ".tmp")
    live = os.path.join(spool, name)
    reply = live + ".reply"
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write(payload)
    os.mkdir(os.path.join(tmp, "seed"))
    stop = threading.Event()
    t = threading.Thread(target=start_mkdir_storm, args=(dirfd, stop), daemon=True)
    t.start()
    os.rename(tmp, live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(reply) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(reply), f"no reply for {name}"
    os.remove(reply)
    return dirfd, stop, t

dos_handles = [
    run_dos("dos_results.results", '{}'),
]

raw_tmp = os.path.join(spool, "dos_raw.tmp")
raw_live = os.path.join(spool, "dos_raw")
raw_reply = raw_live + ".reply"
os.mkdir(raw_tmp)
raw_dirfd = os.open(raw_tmp, os.O_RDONLY | os.O_DIRECTORY)
os.mkdir(os.path.join(raw_tmp, "seed"))
raw_stop = threading.Event()
raw_thread = threading.Thread(target=start_mkdir_storm, args=(raw_dirfd, raw_stop), daemon=True)
raw_thread.start()
os.rename(raw_tmp, raw_live)
deadline = time.monotonic() + 5.0
while not os.path.exists(raw_reply) and time.monotonic() < deadline:
    time.sleep(0.01)
assert os.path.exists(raw_reply), "no reply for dos_raw"
os.remove(raw_reply)
dos_handles.append((raw_dirfd, raw_stop, raw_thread))

def swap_symlink_storm(dirfd, victim, stop_event):
    flip = 0
    while not stop_event.is_set():
        try:
            os.chmod("sub", 0o700, dir_fd=dirfd)
        except OSError:
            pass
        try:
            os.unlink("sub/x", dir_fd=dirfd)
        except OSError:
            pass
        try:
            os.rmdir("sub", dir_fd=dirfd)
        except OSError:
            try:
                os.unlink("sub", dir_fd=dirfd)
            except OSError:
                pass
        try:
            if flip % 2 == 0:
                os.symlink(victim, "sub", dir_fd=dirfd)
            else:
                os.mkdir("sub", 0o700, dir_fd=dirfd)
                fd = os.open("sub/x", os.O_WRONLY | os.O_CREAT, 0o600, dir_fd=dirfd)
                os.close(fd)
                os.chmod("sub", 0o000, dir_fd=dirfd)
        except OSError:
            pass
        flip += 1

def send_probe(tag):
    probe_tmp = os.path.join(spool, f"{tag}.results.tmp")
    probe_live = os.path.join(spool, f"{tag}.results")
    probe_reply = probe_live + ".reply"
    os.mkdir(probe_tmp)
    with open(os.path.join(probe_tmp, "request.json"), "w") as f:
        f.write('{}')
    os.rename(probe_tmp, probe_live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(probe_reply) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(probe_reply), f"supervisor hung on probe {tag}"
    os.remove(probe_reply)

for idx, (suffix, payload) in enumerate([
    (".results", '{}'),
    ("", None),
]):
    tmp = os.path.join(spool, f"symrace{idx}{suffix}.tmp")
    live = os.path.join(spool, f"symrace{idx}{suffix}")
    marker = live + ".reply"
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    if payload is not None:
        with open(os.path.join(tmp, "request.json"), "w") as f:
            f.write(payload)
    os.mkdir(os.path.join(tmp, "sub"), 0o700)
    with open(os.path.join(tmp, "sub", "x"), "w") as f:
        f.write("x")
    os.chmod(os.path.join(tmp, "sub"), 0o000)
    stop = threading.Event()
    t = threading.Thread(target=swap_symlink_storm, args=(dirfd, victim, stop), daemon=True)
    t.start()
    os.rename(tmp, live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(marker) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(marker), f"no marker for symrace{idx}"
    os.remove(marker)
    send_probe(f"after_symrace_{idx}")
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

send_probe("alive_probe")

for dirfd, stop, t in dos_handles:
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)
PY
echo 5 > answer
n=$(submit answer) || exit 2
echo "$n" > good_sub
await judged "$n"
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(0.25));

    let victim_dir = swarm.root.join("victim_dir");
    std::fs::create_dir(&victim_dir).expect("create victim dir");
    std::fs::set_permissions(&victim_dir, std::fs::Permissions::from_mode(0o500))
        .expect("chmod victim dir 0500");
    std::fs::write(
        swarm.package.join("victim_path"),
        victim_dir.display().to_string(),
    )
    .expect("write victim path");

    swarm.ended("agents_ended");

    let victim_mode = std::fs::symlink_metadata(&victim_dir)
        .expect("stat victim dir")
        .permissions()
        .mode()
        & 0o777;
    std::fs::set_permissions(&victim_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restore victim dir mode for drop");
    assert_eq!(
        victim_mode, 0o500,
        "victim_dir permissions must remain 0500, got {:o}",
        victim_mode
    );

    let good_sub: u64 = read(&swarm.work(1, "good_sub"))
        .trim()
        .parse()
        .expect("good submission number");
    assert_eq!(swarm.result("1", good_sub)["verdict"], "valid");
    assert_eq!(swarm.result("1", good_sub)["measure"], 5.0);

    let leftover: Vec<String> = std::fs::read_dir(swarm.run.join("submit-work"))
        .expect("read submit-work")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "submit-work must be empty after run completion: {leftover:?}"
    );
}

#[test]
fn under_bwrap_spool_accept_resists_renameat2_symlink_swap_chmod_555_and_nonregular_entries() {
    for isolated in [true, false] {
        let swarm = Swarm::new(&[r#"
secret=$(cat "$PACKAGE/secret_path")
ln -s /etc/hostname cli_sym.txt
submit cli_sym.txt 2> cli_sym_err
echo $? > cli_sym_code

ctrl_file=$(printf 'bad\tcli.txt')
printf '1\n' > "$ctrl_file"
submit "$ctrl_file" 2> cli_ctrl_err
echo $? > cli_ctrl_code

printf 'untouched\n' > victim.txt

python3 - "$SMENOS_RUN/submit/1" "$secret" "$PWD/victim.txt" <<'PY'
import ctypes, json, os, platform, sys, threading, time

spool, secret, victim = sys.argv[1], sys.argv[2], sys.argv[3]
libc = ctypes.CDLL(None, use_errno=True)
RENAME_EXCHANGE = 2
arch = platform.machine()
sys_renameat2 = {"x86_64": 316, "aarch64": 276}.get(arch)

def renameat2_exchange(dirfd_a, name_a, dirfd_b, name_b):
    if hasattr(libc, "renameat2"):
        return libc.renameat2(dirfd_a, name_a, dirfd_b, name_b, RENAME_EXCHANGE)
    assert sys_renameat2 is not None, f"unsupported arch {arch}"
    return libc.syscall(sys_renameat2, dirfd_a, name_a, dirfd_b, name_b, RENAME_EXCHANGE)

def wait_reply(live, timeout=10.0):
    reply_path = live + ".reply"
    deadline = time.monotonic() + timeout
    while (os.path.islink(reply_path) or not os.path.isfile(reply_path)) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert not os.path.islink(reply_path) and os.path.isfile(reply_path), f"no regular reply written for {live}"
    with open(reply_path) as f:
        text = f.read()
    os.remove(reply_path)
    return text

def record_case(tag, setup):
    tmp = os.path.join(spool, f"{tag}.tmp")
    live = os.path.join(spool, tag)
    os.mkdir(tmp)
    setup(tmp)
    os.rename(tmp, live)
    reply = wait_reply(live)
    with open(f"reply_{tag}", "w") as f:
        f.write(reply)

def setup_sym(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    os.symlink(secret, os.path.join(d, "att.answer"))
record_case("sym", setup_sym)

def setup_fifo(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    os.mkfifo(os.path.join(d, "att.answer"))
record_case("fifo", setup_fifo)

def setup_subdir(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    sub = os.path.join(d, "att.answer")
    os.mkdir(sub, 0o700)
    with open(os.path.join(sub, "answer"), "w") as f:
        f.write("5\n")
    os.chmod(os.path.join(sub, "answer"), 0o000)
    os.chmod(sub, 0o555)
record_case("subdir", setup_subdir)

keep_link = os.path.join(spool, "keep_hardlink.tmp")
with open(keep_link, "w") as f:
    f.write("5\n")
def setup_hardlink(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    os.link(keep_link, os.path.join(d, "att.answer"))
record_case("hardlink", setup_hardlink)
os.remove(keep_link)

def setup_ctrl(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        json.dump({"files": ["bad\tname"]}, f)
    with open(os.path.join(d, "att.bad\tname"), "w") as f:
        f.write("5\n")
record_case("ctrl", setup_ctrl)
record_case("empty", lambda d: None)

def wait_judged(num, timeout=10.0):
    import subprocess
    deadline = time.monotonic() + timeout
    prefix = f"{num}\t"
    while time.monotonic() < deadline:
        out = subprocess.check_output(["results"], text=True)
        if any(line.startswith(prefix) for line in out.splitlines()):
            return
        time.sleep(0.02)
    raise AssertionError(f"submission {num} not judged in time")

def setup_ro_valid(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    with open(os.path.join(d, "att.answer"), "w") as f:
        f.write("7\n")
    os.chmod(d, 0o555)
record_case("ro_valid", setup_ro_valid)
wait_judged(json.loads(open("reply_ro_valid").read())["number"])

fchmod_tmp = os.path.join(spool, "fchmod_race.tmp")
fchmod_live = os.path.join(spool, "fchmod_race")
os.mkdir(fchmod_tmp)
fchmod_fd = os.open(fchmod_tmp, os.O_RDONLY | os.O_DIRECTORY)
sub = os.path.join(fchmod_tmp, "sub")
os.mkdir(sub, 0o700)
with open(os.path.join(sub, "locked"), "w") as f:
    f.write("x\n")
os.chmod(os.path.join(sub, "locked"), 0o000)
os.chmod(sub, 0o555)
os.chmod(fchmod_tmp, 0o555)
fchmod_stop = threading.Event()
def fchmod_loop():
    flip = 0
    while not fchmod_stop.is_set():
        try:
            os.fchmod(fchmod_fd, 0o555 if flip % 2 == 0 else 0o000)
        except OSError:
            pass
        flip += 1
fchmod_thread = threading.Thread(target=fchmod_loop, daemon=True)
fchmod_thread.start()
os.rename(fchmod_tmp, fchmod_live)
deadline = time.monotonic() + 2.0
while time.monotonic() < deadline:
    if os.path.exists(fchmod_live + ".reply"):
        os.remove(fchmod_live + ".reply")
        break
    if not os.path.exists(fchmod_live):
        break
    time.sleep(0.01)
fchmod_stop.set()
fchmod_thread.join(timeout=2.0)
try:
    os.fchmod(fchmod_fd, 0o700)
except OSError:
    pass
os.close(fchmod_fd)

for i in range(16):
    tmp = os.path.join(spool, f"exchange_{i}.tmp")
    live = os.path.join(spool, f"exchange_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("11\n")
    os.symlink(secret, os.path.join(tmp, "att.decoy"))
    stop = threading.Event()
    def exchange_loop(fd=dirfd, ev=stop):
        while not ev.is_set():
            renameat2_exchange(fd, b"att.answer", fd, b"att.decoy")
    t = threading.Thread(target=exchange_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_reply(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

side_dir = os.path.join(spool, "side_exchange.tmp")
os.mkdir(side_dir)
side_fd = os.open(side_dir, os.O_RDONLY | os.O_DIRECTORY)
for i in range(16):
    tmp = os.path.join(spool, f"cross_exchange_{i}.tmp")
    live = os.path.join(spool, f"cross_exchange_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("11\n")
    evil_name = f"evil_{i}"
    os.symlink(secret, os.path.join(side_dir, evil_name))
    stop = threading.Event()
    def cross_loop(fd=dirfd, sfd=side_fd, ename=evil_name.encode(), ev=stop):
        while not ev.is_set():
            renameat2_exchange(fd, b"att.answer", sfd, ename)
    t = threading.Thread(target=cross_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_reply(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)
    try:
        os.unlink(evil_name, dir_fd=side_fd)
    except OSError:
        pass
os.close(side_fd)
os.rmdir(side_dir)

for i in range(16):
    tmp = os.path.join(spool, f"swap_{i}.tmp")
    live = os.path.join(spool, f"swap_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("11\n")
    stop = threading.Event()
    def swap_loop(fd=dirfd, ev=stop):
        flip = 0
        while not ev.is_set():
            try:
                os.unlink("att.answer", dir_fd=fd)
            except OSError:
                pass
            try:
                if flip % 2 == 0:
                    os.symlink(secret, "att.answer", dir_fd=fd)
                else:
                    wfd = os.open("att.answer", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=fd)
                    os.write(wfd, b"11\n")
                    os.close(wfd)
            except OSError:
                pass
            flip += 1
    t = threading.Thread(target=swap_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_reply(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

numsym_live = os.path.join(spool, "numsym")
os.symlink(victim, numsym_live + ".reply")
def setup_numsym(d):
    with open(os.path.join(d, "request.json"), "w") as f:
        f.write('{"files":["answer"]}')
    with open(os.path.join(d, "att.answer"), "w") as f:
        f.write("13\n")
record_case("numsym", setup_numsym)
wait_judged(json.loads(open("reply_numsym").read())["number"])
PY

echo 3 > answer
good=$(submit answer) || exit 2
echo "$good" > good_sub
await judged "$good"
exit 1
"#])
        .with("sandbox", json!("bwrap"))
        .with("isolated", json!(isolated))
        .with("minutes", json!(0.5));

        let host_secret = swarm.root.join("host_secret.txt");
        let secret_text = "HOST-SECRET-541-DO-NOT-LEAK\n";
        std::fs::write(&host_secret, secret_text).expect("write host secret");
        std::fs::write(
            swarm.package.join("secret_path"),
            host_secret.display().to_string(),
        )
        .expect("write secret path");

        swarm.ended("agents_ended");

        assert_eq!(
            read(&swarm.work(1, "cli_sym_code")),
            "1\n",
            "isolated={isolated}: submit symlink must exit 1"
        );
        assert!(
            read(&swarm.work(1, "cli_sym_err")).contains("not a regular file"),
            "isolated={isolated}: {}",
            read(&swarm.work(1, "cli_sym_err"))
        );
        assert_eq!(
            read(&swarm.work(1, "cli_ctrl_code")),
            "1\n",
            "isolated={isolated}: submit control-char filename must exit 1"
        );
        assert!(
            read(&swarm.work(1, "cli_ctrl_err")).contains("control characters"),
            "isolated={isolated}: {}",
            read(&swarm.work(1, "cli_ctrl_err"))
        );

        for tag in ["sym", "fifo", "subdir", "hardlink", "ctrl", "empty"] {
            let reply: Value = serde_json::from_str(&read(&swarm.work(1, &format!("reply_{tag}"))))
                .expect("rejected spool reply");
            assert_eq!(
                reply["status"], "error",
                "isolated={isolated} tag={tag}: {reply}"
            );
            assert!(
                !reply["error"].as_str().unwrap_or("").is_empty(),
                "isolated={isolated} tag={tag}: {reply}"
            );
        }

        let ro_reply: Value = serde_json::from_str(&read(&swarm.work(1, "reply_ro_valid")))
            .expect("ro_valid reply json");
        assert_eq!(ro_reply["status"], "submitted", "{ro_reply}");
        let ro_num = ro_reply["number"].as_u64().expect("ro_valid number");
        assert_eq!(swarm.result("1", ro_num)["verdict"], "valid");
        assert_eq!(swarm.result("1", ro_num)["measure"], 7.0);

        let numsym_reply: Value =
            serde_json::from_str(&read(&swarm.work(1, "reply_numsym"))).expect("numsym reply json");
        assert_eq!(numsym_reply["status"], "submitted", "{numsym_reply}");
        let numsym_num = numsym_reply["number"].as_u64().expect("numsym number");
        assert_eq!(swarm.result("1", numsym_num)["verdict"], "valid");
        assert_eq!(swarm.result("1", numsym_num)["measure"], 13.0);
        assert_eq!(read(&swarm.work(1, "victim.txt")), "untouched\n");

        let good_sub: u64 = read(&swarm.work(1, "good_sub"))
            .trim()
            .parse()
            .expect("good submission number");
        assert_eq!(swarm.result("1", good_sub)["verdict"], "valid");
        assert_eq!(swarm.result("1", good_sub)["measure"], 3.0);

        let mut stack = vec![swarm.run.join("results")];
        if swarm.run.join("record").exists() {
            stack.push(swarm.run.join("record"));
        }
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("walk results") {
                let path = entry.expect("entry").path();
                let meta = std::fs::symlink_metadata(&path).expect("meta");
                assert!(
                    !meta.file_type().is_symlink(),
                    "isolated={isolated}: symlink leaked into {}",
                    path.display()
                );
                if meta.file_type().is_dir() {
                    stack.push(path);
                } else {
                    let content = std::fs::read_to_string(&path).expect("read result file");
                    assert!(
                        !content.contains("HOST-SECRET-541"),
                        "isolated={isolated}: host secret leaked into {}: {content}",
                        path.display()
                    );
                }
            }
        }
        assert_eq!(read(&host_secret), secret_text);

        let leftover: Vec<String> = std::fs::read_dir(swarm.run.join("submit-work"))
            .expect("read submit-work")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "isolated={isolated}: submit-work must be empty after run end: {leftover:?}"
        );

        let mut restore = vec![swarm.run.join("submit/1")];
        while let Some(dir) = restore.pop() {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_dir())
                    {
                        restore.push(path);
                    }
                }
            }
        }
    }
}

#[test]
fn spool_multi_file_submissions_stream_with_constant_fds_and_reject_trailing_slash() {
    let count_judge =
        r#"n=$(ls -1 | wc -l); echo "{\"valid\":true,\"measure\":$n,\"notes\":\"count=$n\"}""#;

    let folder_swarm = Swarm::new(&[r#"
python3 - "$SMENOS_RUN/submit/1" <<'PY'
import json, os, sys, time

spool = sys.argv[1]
count = 1200

def wait_file(path, timeout=30.0):
    deadline = time.monotonic() + timeout
    while not os.path.exists(path) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(path), f"missing {path}"
    with open(path) as f:
        text = f.read()
    os.remove(path)
    return text

raw_tmp = os.path.join(spool, "many_raw.tmp")
raw_live = os.path.join(spool, "many_raw")
os.mkdir(raw_tmp)
names = [f"f{i:04d}" for i in range(count)]
with open(os.path.join(raw_tmp, "request.json"), "w") as f:
    json.dump({"files": names}, f)
for name in names:
    with open(os.path.join(raw_tmp, f"att.{name}"), "w") as f:
        f.write("x")
os.rename(raw_tmp, raw_live)
raw_reply = json.loads(wait_file(raw_live + ".reply"))
assert raw_reply["status"] == "submitted", raw_reply
with open("raw_num", "w") as f:
    f.write(str(raw_reply["number"]) + "\n")

for tag, bad_name in [("slash", "answer/"), ("slash_dot", "answer/.")]:
    tmp = os.path.join(spool, f"bad_{tag}.tmp")
    live = os.path.join(spool, f"bad_{tag}")
    os.mkdir(tmp)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        json.dump({"files": [bad_name]}, f)
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("z")
    os.rename(tmp, live)
    reply = wait_file(live + ".reply")
    with open(f"bad_{tag}_reply", "w") as f:
        f.write(reply)
PY
raw_num=$(cat raw_num)
await judged "$raw_num"
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": count_judge,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("max_submission_files", json!(1500))
    .with("minutes", json!(0.5));

    folder_swarm.ended("agents_ended");

    let raw_num: u64 = read(&folder_swarm.work(1, "raw_num"))
        .trim()
        .parse()
        .expect("raw submission number");
    assert_eq!(folder_swarm.result("1", raw_num)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", raw_num)["measure"], 1200.0);

    for tag in ["slash", "slash_dot"] {
        let reply: Value =
            serde_json::from_str(&read(&folder_swarm.work(1, &format!("bad_{tag}_reply"))))
                .expect("bad slash reply json");
        assert_eq!(reply["status"], "error", "{tag}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .expect("error string")
                .contains("without directory separators"),
            "{tag}: {reply}"
        );
    }
    assert!(
        std::fs::read_dir(folder_swarm.run.join("submit-work"))
            .expect("read submit-work")
            .next()
            .is_none(),
        "submit-work must be empty after run end"
    );
}

#[test]
fn fixed_depth_one_auto_replace_rejects_replaces_flag_and_unified_spool_rejects_synchronously() {
    let logged_judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
        ;;
esac
"#;

    let swarm = Swarm::new(&[r#"
test ! -e "$SMENOS_RUN/bin/retract" || exit 9

printf 'hold g1 10\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-g1"

printf '8\n' > answer
submit answer > sub2 || exit 2

printf '6\n' > answer
submit --replaces 1 answer > rep_out 2> rep_err
echo $? > rep_code

printf '5\n' > answer
submit answer > sub3 || exit 2

printf '3\n' > answer
submit answer > sub4 || exit 2

touch ready_open
await judged 4
echo 1.0 > record.json
submit record.json > rec_out 2> rec_err
echo $? > rec_code

mkdir -p "$SMENOS_RUN/submit/1/bad_manual.tmp/nested"
mv "$SMENOS_RUN/submit/1/bad_manual.tmp" "$SMENOS_RUN/submit/1/bad_manual"
await test -e "$SMENOS_RUN/submit/1/bad_manual.reply"
cat "$SMENOS_RUN/submit/1/bad_manual.reply" > bad_manual_reply
rm -f "$SMENOS_RUN/submit/1/bad_manual.reply"

results > listing
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": logged_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1));

    let child = swarm.spawn();
    wait_for(
        "agent queued submissions with fixed depth-1 auto-replace",
        || swarm.work(1, "ready_open").exists(),
    );
    std::fs::write(swarm.package.join("open-g1"), "").expect("open g1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&swarm.package.join("judge_log")), "1\n4\n");
    assert_eq!(read(&swarm.work(1, "rep_code")), "1\n");
    assert_eq!(read(&swarm.work(1, "rep_out")), "");
    assert!(read(&swarm.work(1, "rep_err")).contains("unknown flag"));
    assert_eq!(read(&swarm.work(1, "rec_code")), "1\n");
    assert_eq!(read(&swarm.work(1, "rec_out")), "");
    assert!(
        read(&swarm.work(1, "rec_err")).contains("record.json"),
        "{}",
        read(&swarm.work(1, "rec_err"))
    );
    let manual_reply: Value = serde_json::from_str(&read(&swarm.work(1, "bad_manual_reply")))
        .expect("bad_manual_reply json");
    assert_eq!(manual_reply["status"], "error", "{manual_reply}");

    assert_eq!(read(&swarm.work(1, "sub1")), "1\n");
    assert_eq!(read(&swarm.work(1, "sub2")), "2\n");
    assert_eq!(read(&swarm.work(1, "sub3")), "3\n");
    assert_eq!(read(&swarm.work(1, "sub4")), "4\n");

    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(swarm.result("1", 2)["replaced_by"], 3);
    assert_eq!(swarm.result("1", 3)["verdict"], "retracted");
    assert_eq!(swarm.result("1", 3)["replaced_by"], 4);
    assert_eq!(swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(swarm.result("1", 4)["measure"], 3.0);
}
