use super::*;

#[test]
fn slot_referee_blind_isolation_persists_state_and_rejects_cross_slot_and_stop_run() {
    let ref_script = r#"
import json, os, pathlib, sys
data = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
count_file = state_dir / "count"
count = int(count_file.read_text()) + 1 if count_file.exists() else 1
count_file.write_text(str(count))
if data.get("agent") == 1:
    meta = {
        "input": data,
        "has_baton_env": "SMENOS_BATON" in os.environ,
        "has_baton_dir": pathlib.Path("/baton").exists(),
        "has_proxy_env": "SMENOS_PROXY_SOCKET" in os.environ,
        "count": count,
    }
    (state_dir / f"seen_{count}.json").write_text(json.dumps(meta))
    print(json.dumps({"actions": [
        {"kind": "warn_agent", "agent": 2, "message": "cross slot warn"},
        {"kind": "reset_leg", "agent": 2, "reason": "cross slot reset"},
        {"kind": "stop_run", "reason": "slot cannot stop run"},
        {"kind": "warn_agent", "agent": 1, "message": "clean\x07\nline\tmsg"}
    ]}))
else:
    print(json.dumps({"actions": []}))
"#;

    let swarm = Swarm::new(&[
        r#"
printf '{"key":"blind-own"}\n' > finding.json
n1=$(submit finding.json)
await judged "$n1"
await test -e "$ROOT/a2_judged"
for t in 1 2; do printf '{"event":"tool","command":"probe_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
until ls "$session"/inbox/*-referee-warn.md >/dev/null 2>&1; do :; done
cat "$session"/inbox/*-referee-warn.md > "$ROOT/a1_warn.txt"
idle
"#,
        r#"
printf '{"key":"peer-secret"}\n' > finding.json
n2=$(submit finding.json)
await judged "$n2"
touch "$ROOT/a2_judged"
idle
"#,
    ])
    .manifest_json(json!({
        "roles": { "hunter": "blind", "auditor": "observe" },
        "objective": { "kind": "catalog" },
        "judge": {
            "sandbox": "none",
            "command": "python3 -c 'import json; d=json.load(open(\"finding.json\")); print(json.dumps({\"status\":\"valid\",\"key\":d[\"key\"],\"feedback\":d[\"key\"]}))'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/slot_iso.py\"",
            "scope": "slot",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with("leg_dollars", json!(5.0))
    .with(
        "agents",
        json!([
            { "role": "hunter" },
            { "role": "auditor" }
        ]),
    );
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/slot_iso.py"), ref_script)
        .expect("write slot_iso.py");

    let mut child = swarm.spawn();
    wait_for("blind slot referee checked and warned agent 1", || {
        swarm.root.join("a1_warn.txt").exists() && !swarm.events_named("referee_check").is_empty()
    });
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let meta: Value =
        serde_json::from_str(&read(&swarm.run.join("referee-state/slot-1/seen_1.json")))
            .expect("seen_1.json");
    assert_eq!(meta["has_baton_env"], json!(false));
    assert_eq!(meta["has_baton_dir"], json!(false));
    assert_eq!(meta["has_proxy_env"], json!(false));
    assert_eq!(meta["count"], json!(1));

    let inp = &meta["input"];
    assert_eq!(inp["scope"], json!("slot"));
    assert_eq!(inp["agent"], json!(1));
    assert_eq!(inp["baton"], json!("blind"));
    assert!(inp.get("active_baton_ids").is_none());
    assert!(inp.get("leg_dollars").is_none());
    assert!(inp.get("leg_budget_dollars").is_none());
    let frac = inp["leg_budget_fraction"]
        .as_f64()
        .expect("leg_budget_fraction");
    assert!((0.0..=1.0).contains(&frac), "fraction out of range: {frac}");
    let visible = inp["visible_results"].as_array().expect("visible_results");
    assert_eq!(visible.len(), 1, "{visible:?}");
    assert_eq!(visible[0]["key"], json!("blind-own"));
    assert_eq!(inp["leg_valid_submissions"], json!(1));
    assert_eq!(inp["visible_results_total"], json!(1));
    assert_eq!(inp["work_inventory_truncated"], json!(false));
    assert_eq!(inp["referee_warn_count"], json!(0));

    let warn_text = read(&swarm.root.join("a1_warn.txt"));
    assert_eq!(warn_text, "clean line msg\n");

    let ref_evs = swarm.events_named("referee_check");
    assert_eq!(ref_evs.len(), 1);
    assert_eq!(ref_evs[0]["trigger"], json!("slot"));
    assert_eq!(ref_evs[0]["stale_discarded"], json!(true));
    assert!(swarm.events_named("leg_reset").is_empty());
    assert!(swarm.run.join("referee-state/slot-1/count").exists());
}

#[test]
fn swarm_referee_discards_blind_warn_agent_and_omits_digest() {
    let ref_script = r#"
import json, os, pathlib, sys
data = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
(state_dir / "swarm_seen.json").write_text(json.dumps(data))
print(json.dumps({"actions": [
    {"kind": "warn_agent", "agent": 1, "message": "GLOBAL_LEAK_FOR_BLIND"},
    {"kind": "warn_agent", "agent": 2, "message": "OBSERVE_OK_WARN"}
]}))
"#;

    let swarm = Swarm::new(&[
        r#"
for t in 1 2; do printf '{"event":"tool","command":"s1_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
idle
"#,
        r#"
until ls "$session"/inbox/*-referee-warn.md >/dev/null 2>&1; do :; done
cat "$session"/inbox/*-referee-warn.md > "$ROOT/a2_warn.txt"
idle
"#,
    ])
    .manifest_json(json!({
        "roles": { "hunter": "blind", "auditor": "observe" },
        "objective": { "kind": "catalog" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"invalid\",\"code\":\"x\",\"feedback\":\"x\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/swarm_iso.py\"",
            "scope": "swarm",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with(
        "agents",
        json!([
            { "role": "hunter" },
            { "role": "auditor" }
        ]),
    );
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/swarm_iso.py"), ref_script)
        .expect("write swarm_iso.py");

    let mut child = swarm.spawn();
    wait_for("swarm referee warned observe slot only", || {
        swarm.root.join("a2_warn.txt").exists() && !swarm.events_named("referee_check").is_empty()
    });
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let seen: Value = serde_json::from_str(&read(
        &swarm.run.join("referee-state/swarm/swarm_seen.json"),
    ))
    .expect("swarm_seen.json");
    assert_eq!(seen["scope"], json!("swarm"));
    assert!(seen["agents"][0].get("digest").is_none());
    assert!(seen["agents"][1].get("digest").is_none());
    assert_eq!(read(&swarm.root.join("a2_warn.txt")), "OBSERVE_OK_WARN\n");
    let a1_inbox = swarm.run.join("agents/1/inbox");
    let a1_has_warn = std::fs::read_dir(&a1_inbox)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("referee-warn"));
    assert!(
        !a1_has_warn,
        "blind slot must never receive swarm warn_agent"
    );
    let ref_evs = swarm.events_named("referee_check");
    assert_eq!(ref_evs[0]["trigger"], json!("swarm"));
    assert_eq!(ref_evs[0]["stale_discarded"], json!(true));
}

#[test]
fn referee_model_proxy_pins_model_and_meters_spend() {
    use std::sync::{Arc, Mutex};

    let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
    let sm_bg = Arc::clone(&seen_models);
    let (port, _) = spawn_concurrent_mock_model_server(move |body, _| {
        let model = body["model"].as_str().unwrap_or("").to_owned();
        sm_bg.lock().expect("models").push(model);
        if body.get("model").and_then(Value::as_str) == Some("spoofed-model") {
            return (
                400,
                "application/json",
                json!({"error":{"message":"unexpected spoof"}}).to_string(),
            );
        }
        (
            200,
            "application/json",
            json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }],
                "usage": {
                    "input_tokens": 500,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 100
                }
            })
            .to_string(),
        )
    });

    let ref_script = r#"
import http.client, json, os, socket, sys
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p): super().__init__("localhost", timeout=20); self.p = p
    def connect(self): s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(self.p); self.sock = s
data = json.load(sys.stdin)
sock = os.environ["SMENOS_PROXY_SOCKET"]
conn = UnixHTTP(sock)
spoof = {"model": "spoofed-model", "store": False, "input": [{"role": "user", "content": "x"}]}
conn.request("POST", "/responses", body=json.dumps(spoof).encode(), headers={"Content-Type": "application/json"})
r_spoof = conn.getresponse()
r_spoof.read()
conn.close()
assert r_spoof.status == 400, f"expected 400 on spoofed model, got {r_spoof.status}"
conn2 = UnixHTTP(sock)
body = {"model": os.environ["SMENOS_REFEREE_MODEL"], "store": False, "input": [{"role": "user", "content": "check"}]}
conn2.request("POST", "/responses", body=json.dumps(body).encode(), headers={"Content-Type": "application/json"})
r_ok = conn2.getresponse()
r_ok.read()
conn2.close()
assert r_ok.status == 200, f"expected 200, got {r_ok.status}"
print(json.dumps({"actions": [{"kind": "reset_leg", "agent": int(data["agent"]), "reason": "check reset"}]}))
"#;

    let swarm = Swarm::new(&[r#"
if [ ! -f "$ROOT/leg1_done" ]; then
    touch "$ROOT/leg1_done"
    for t in 1 2; do printf '{"event":"tool","command":"step_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
    idle
fi
touch "$ROOT/leg2_started"
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/proxy_ref.py\"",
            "scope": "slot",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with(
        "referee_model",
        json!({
            "provider": "openai-responses",
            "model": "pinned-ref-model",
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "prices": { "input": 2.0, "cached_input": 0.2, "output": 4.0 }
        }),
    );
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/proxy_ref.py"), ref_script)
        .expect("write proxy_ref.py");

    let mut child = swarm.spawn();
    wait_for(
        "proxy-metered referee check recorded and leg 2 started",
        || {
            !swarm.events_named("referee_check").is_empty()
                && swarm.root.join("leg2_started").exists()
        },
    );
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(
        seen_models.lock().expect("models").as_slice(),
        &["pinned-ref-model".to_owned()]
    );
    let ref_ev = &swarm.events_named("referee_check")[0];
    assert_eq!(ref_ev["status"], json!("ok"));
    assert_eq!(ref_ev["input_tokens"], json!(500));
    assert_eq!(ref_ev["output_tokens"], json!(100));
    let billed = ref_ev["referee_spend_dollars"].as_f64().expect("spend");
    assert!((billed - 0.0014).abs() < 1e-9, "billed={billed}");
    assert!(swarm.run.join("proxy-usage/referee.json").exists());
}

#[test]
fn init_package_referee_plateau_scaffold_passes_check() {
    let swarm = Swarm::new(&["exit 0"]);
    let pkg_dir = swarm.root.join("scaffold-pkg");
    let out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args([
            "init-package",
            pkg_dir.to_str().expect("utf8"),
            "--referee",
            "plateau",
        ])
        .output()
        .expect("init-package");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(pkg_dir.join("referee/plateau.py").is_file());
    let manifest: Value =
        serde_json::from_str(&read(&pkg_dir.join("manifest.json"))).expect("manifest");
    assert_eq!(manifest["referee"]["scope"], json!("slot"));
    assert_eq!(manifest["referee"]["check_every_turns"], json!(25));
    assert!(manifest["referee"].get("sandbox").is_none());

    let check_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check", pkg_dir.to_str().expect("utf8")])
        .output()
        .expect("check pkg");
    assert!(
        check_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&check_out.stderr)
    );
}

#[test]
fn referee_quota_metering_and_budget_reconciliation() {
    let (quota_port, _) = spawn_concurrent_mock_model_server(|_, _| {
        (
            402,
            "application/json",
            json!({"error": {"message": "referee account quota exhausted"}}).to_string(),
        )
    });
    let quota_ref = r#"
import http.client, json, os, socket, sys
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p): super().__init__("localhost", timeout=20); self.p = p
    def connect(self): s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(self.p); self.sock = s
data = json.load(sys.stdin)
c = UnixHTTP(os.environ["SMENOS_PROXY_SOCKET"])
c.request("POST", "/responses", body=json.dumps({"model": os.environ["SMENOS_REFEREE_MODEL"], "store": False, "input": [{"role": "user", "content": "q"}]}).encode(), headers={"Content-Type": "application/json"})
r = c.getresponse(); r.read(); c.close()
print(json.dumps({"actions": [{"kind": "reset_leg", "agent": int(data["agent"]), "reason": "must discard on quota"}]}))
"#;
    let q_swarm = Swarm::new(&[
        r#"
for t in 1 2; do printf '{"event":"tool","command":"q_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
await test -e "$ROOT/release_worker"
echo 7 > answer
n=$(submit answer)
await judged "$n"
touch "$ROOT/worker_survived"
idle
"#,
    ])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":7.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/quota_ref.py\"",
            "scope": "slot",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with(
        "referee_model",
        json!({
            "provider": "openai-responses",
            "account": "ref-only",
            "model": "ref-quota-model",
            "api_base": format!("http://127.0.0.1:{quota_port}/v1"),
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
    q_swarm.add_account(
        "ref-only",
        r#"{"provider":"openai-responses","api_key":"sk-ref-only"}"#,
    );
    std::fs::create_dir_all(q_swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(q_swarm.package.join("referee/quota_ref.py"), quota_ref)
        .expect("write quota_ref.py");
    let mut q_child = q_swarm.spawn();
    wait_for("quota referee_check error emitted", || {
        !q_swarm.events_named("referee_check").is_empty()
    });
    let q_ev = &q_swarm.events_named("referee_check")[0];
    assert_eq!(q_ev["status"], json!("error"));
    assert!(
        q_ev["error"]
            .as_str()
            .is_some_and(|e| e.contains("referee account quota exhausted")),
        "{q_ev}"
    );
    std::fs::write(q_swarm.root.join("release_worker"), "").expect("release worker");
    wait_for(
        "healthy worker completed submission after dedicated referee quota",
        || q_swarm.root.join("worker_survived").exists(),
    );
    signal(&q_child, "TERM");
    exited(&mut q_child);
    q_swarm.wait_end("interrupted");
    assert!(q_swarm.events_named("leg_reset").is_empty());
    assert!(q_swarm.events_named("agent_quiesced").is_empty());

    let (meter_port, _) = spawn_concurrent_mock_model_server(|_, _| {
        (
            200,
            "application/json",
            json!({
                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}]
            })
            .to_string(),
        )
    });
    let m_swarm = Swarm::new(&[r#"
for t in 1 2; do printf '{"event":"tool","command":"m_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/quota_ref.py\"",
            "scope": "slot",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(6.0))
    .with(
        "referee_model",
        json!({
            "provider": "openai-responses",
            "model": "ref-meter-model",
            "api_base": format!("http://127.0.0.1:{meter_port}/v1"),
            "prices": { "input": 100.0, "cached_input": 10.0, "output": 100.0 }
        }),
    );
    std::fs::create_dir_all(m_swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(m_swarm.package.join("referee/quota_ref.py"), quota_ref)
        .expect("write quota_ref.py");
    let mut m_child = m_swarm.spawn();
    wait_for("metering error recorded on referee_check", || {
        !m_swarm.events_named("referee_check").is_empty()
    });
    signal(&m_child, "TERM");
    exited(&mut m_child);
    m_swarm.wait_end("interrupted");
    let m_ev = &m_swarm.events_named("referee_check")[0];
    assert_eq!(m_ev["status"], json!("error"));
    assert!(
        m_ev["error"].as_str().is_some_and(
            |e| e.contains("referee model returned a 2xx response without token usage")
        ),
        "{m_ev}"
    );
    assert!(
        m_ev["referee_spend_dollars"].as_f64().unwrap_or(0.0) > 0.0,
        "conservative estimate must be billed: {m_ev}"
    );
    assert!(
        m_swarm.events_named("leg_reset").is_empty(),
        "metering_error must discard referee actions"
    );

    let ledger_path = m_swarm.run.join("proxy-usage/referee.json");
    std::fs::write(
        &ledger_path,
        json!({
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
            "settled_dollars": 4.0
        })
        .to_string()
            + "\n",
    )
    .expect("seed crash referee ledger");
    let st_out = m_swarm
        .command("status")
        .arg("--json")
        .output()
        .expect("status json");
    assert!(st_out.status.success());
    let st_json: Value = serde_json::from_slice(&st_out.stdout).expect("parse status");
    assert!(
        st_json["referee_spend_dollars"].as_f64().unwrap_or(0.0) >= 4.0,
        "status must reconcile proxy-usage/referee.json: {st_json}"
    );

    let (ok_port, _) = spawn_concurrent_mock_model_server(|_, _| {
        (
            200,
            "application/json",
            json!({
                "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 50}
            })
            .to_string(),
        )
    });
    let m_swarm = m_swarm
        .with(
            "referee_model",
            json!({
                "provider": "openai-responses",
                "model": "ref-meter-model",
                "api_base": format!("http://127.0.0.1:{ok_port}/v1"),
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 1.0 }
            }),
        )
        .with(
            "referee",
            json!({
                "command": "python3 \"$PACKAGE/referee/quota_ref.py\"",
                "scope": "slot",
                "every_seconds": 1,
                "check_every_turns": 2,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }),
        );
    let mut c_child = m_swarm.start("continue");
    wait_for(
        "continued referee proxy call succeeded with 4/6 budget spent",
        || {
            m_swarm.events_named("referee_check").len() >= 2
                && m_swarm.events_named("leg_reset").len() == 1
        },
    );
    signal(&c_child, "TERM");
    exited(&mut c_child);
    wait_for("part 2 end", || m_swarm.events_named("end").len() == 2);
    let c_ev = &m_swarm.events_named("referee_check")[1];
    assert_eq!(c_ev["status"], json!("ok"), "{c_ev}");
}

#[test]
fn swarm_referee_steering_invalidation_and_stop_run_staleness() {
    let hold_py = r#"
import json, os, pathlib, sys
data = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
call_file = state_dir / "n"
n = int(call_file.read_text()) + 1 if call_file.exists() else 1
call_file.write_text(str(n))
if n == 1:
    (state_dir / "in_flight_1").write_text("1")
    while not (state_dir / "release_1").exists():
        pass
    print(json.dumps({"actions": [
        {"kind": "warn_agent", "agent": 1, "message": "STALE_AFTER_STEER"},
        {"kind": "stop_run", "reason": "stale stop after move"}
    ]}))
else:
    print(json.dumps({"actions": [{"kind": "stop_run", "reason": "target reached"}]}))
"#;
    let swarm = Swarm::new(&[r#"
for t in 1 2; do printf '{"event":"tool","command":"a_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
await test -e "$ROOT/do_submit"
echo 10 > answer
n=$(submit answer)
await judged "$n"
touch "$ROOT/sub_done"
await test -e "$ROOT/trigger_second"
for t in 3 4; do printf '{"event":"tool","command":"b_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":10.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/hold_swarm.py\"",
            "scope": "swarm",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0));
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/hold_swarm.py"), hold_py)
        .expect("write hold_swarm.py");

    let mut child = swarm.spawn();
    let swarm_state = swarm.run.join("referee-state/swarm");
    wait_for("first swarm referee in flight", || {
        swarm_state.join("in_flight_1").exists()
    });
    assert!(
        swarm
            .command("modify")
            .args(["1", "--message", "live steer invalidates in-flight swarm"])
            .output()
            .expect("modify")
            .status
            .success()
    );
    std::fs::write(swarm.root.join("do_submit"), "").expect("trigger submit");
    wait_for("submission settled while swarm referee held", || {
        swarm.root.join("sub_done").exists()
    });
    std::fs::write(swarm_state.join("release_1"), "").expect("release swarm ref 1");
    wait_for("first swarm referee settled as stale", || {
        swarm.events_named("referee_check").len() == 1
    });
    let ev1 = &swarm.events_named("referee_check")[0];
    assert_eq!(ev1["stale_discarded"], json!(true), "{ev1}");
    assert!(ev1.get("stop_reason").is_none(), "{ev1}");
    assert!(swarm.events_named("end").is_empty());
    let a1_has_warn = std::fs::read_dir(swarm.run.join("agents/1/inbox"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("referee-warn"));
    assert!(
        !a1_has_warn,
        "steered slot must not receive stale swarm warn"
    );

    std::fs::write(swarm.root.join("trigger_second"), "").expect("trigger second swarm check");
    exited(&mut child);
    swarm.wait_end("stalled");
    let ref_evs = swarm.events_named("referee_check");
    assert_eq!(ref_evs.len(), 2, "{ref_evs:?}");
    assert_eq!(ref_evs[1]["stop_reason"], json!("target reached"));
    let end_ev = &swarm.events_named("end")[0];
    assert_eq!(end_ev["output_last_line"], json!("target reached"));
}

#[test]
fn plateau_scaffold_fail_closed_peer_isolation_and_warning_confirmation() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let swarm = Swarm::new(&["exit 0"]);
    let pkg_dir = swarm.root.join("pareto-plateau-pkg");
    let init_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args([
            "init-package",
            pkg_dir.to_str().expect("utf8"),
            "--objective",
            "pareto-frontier",
            "--referee",
            "plateau",
        ])
        .output()
        .expect("init-package");
    assert!(
        init_out.status.success(),
        "{}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let manifest: Value =
        serde_json::from_str(&read(&pkg_dir.join("manifest.json"))).expect("manifest");
    assert_eq!(manifest["objective"]["max_entries"], json!(12));
    assert_eq!(
        manifest["objective"]["metrics"]["quality"]["min_delta"],
        json!(0.5)
    );
    assert_eq!(
        manifest["objective"]["metrics"]["cost"]["min_delta"],
        json!(0.5)
    );

    let script_path = pkg_dir.join("referee/plateau.py");
    let state_dir = swarm.root.join("plat-state");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let run_script = |stdin_json: Value, envs: &[(&str, &str)]| -> std::process::Output {
        let mut cmd = Command::new("python3");
        cmd.arg(&script_path)
            .env("SMENOS_REFEREE_STATE", &state_dir)
            .env_remove("SMENOS_PROXY_SOCKET")
            .env_remove("SMENOS_REFEREE_MODEL")
            .env_remove("SMENOS_REFEREE_PROVIDER")
            .env_remove("SMENOS_REFEREE_MAX_OUTPUT_TOKENS")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn plateau.py");
        let payload = serde_json::to_vec(&stdin_json).expect("ser");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(&payload)
            .expect("write stdin");
        child.wait_with_output().expect("wait plateau.py")
    };

    let base_input = |leg_valid: u64, warn_count: u64, visible: Value| {
        json!({
            "scope": "slot",
            "agent": 1,
            "role": "solver",
            "baton": "observe",
            "leg": 1,
            "tool_calls": 60,
            "leg_submissions": leg_valid,
            "leg_valid_submissions": leg_valid,
            "leg_elapsed_seconds": 10,
            "leg_budget_fraction": 0.2,
            "context_fraction": 0.2,
            "work_inventory": [],
            "work_total_files": 0,
            "work_inventory_truncated": false,
            "recent_trace": [],
            "visible_results": visible,
            "visible_results_total": 0,
            "referee_warn_count": warn_count
        })
    };

    let out0 = run_script(base_input(0, 0, json!([])), &[]);
    assert!(out0.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out0.stdout).expect("j0"),
        json!({"actions": []})
    );
    let state_before_503 = read(&state_dir.join("state.json"));

    let serve_once = |sock_name: &str, response_bytes: Vec<u8>| {
        let sock_path = swarm.root.join(sock_name);
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind unix sock");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = stream.read(&mut tmp).expect("read");
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&req_buf[..pos]);
                    let clen = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if req_buf.len() >= pos + 4 + clen {
                        break;
                    }
                }
            }
            let _ = stream.write_all(&response_bytes);
            String::from_utf8_lossy(&req_buf).into_owned()
        });
        (sock_path, handle)
    };

    let (sock_503, t_503) = serve_once(
        "s503.sock",
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy".to_vec(),
    );
    let out_503 = run_script(
        base_input(0, 0, json!([])),
        &[
            ("SMENOS_PROXY_SOCKET", sock_503.to_str().expect("utf8")),
            ("SMENOS_REFEREE_MODEL", "m1"),
            ("SMENOS_REFEREE_PROVIDER", "openai-responses"),
        ],
    );
    let _ = t_503.join().expect("join 503");
    assert!(
        !out_503.status.success(),
        "HTTP 503 with proxy configured must fail closed instead of heuristic fallback"
    );
    assert_eq!(read(&state_dir.join("state.json")), state_before_503);

    let reset_body = json!({
        "content": [{"type": "text", "text": "{\"decision\":\"RESET\",\"diagnosis\":\"looping\"}"}]
    })
    .to_string();
    let ant_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reset_body}",
        reset_body.len()
    )
    .into_bytes();

    let peer_visible = json!([{"number": 99, "agent": 2, "leg": 1, "verdict": "valid"}]);
    let (sock_s1, t_s1) = serve_once("ant1.sock", ant_resp.clone());
    let out_s1 = run_script(
        base_input(0, 0, peer_visible.clone()),
        &[
            ("SMENOS_PROXY_SOCKET", sock_s1.to_str().expect("utf8")),
            ("SMENOS_REFEREE_MODEL", "claude-test"),
            ("SMENOS_REFEREE_PROVIDER", "anthropic"),
            ("SMENOS_REFEREE_MAX_OUTPUT_TOKENS", "321"),
        ],
    );
    let raw_ant_req = t_s1.join().expect("join ant1");
    assert!(
        out_s1.status.success(),
        "{}",
        String::from_utf8_lossy(&out_s1.stderr)
    );
    assert!(
        raw_ant_req
            .to_ascii_lowercase()
            .contains("anthropic-version: 2023-06-01"),
        "missing anthropic-version header: {raw_ant_req}"
    );
    assert!(
        raw_ant_req.contains("\"max_tokens\": 321") || raw_ant_req.contains("\"max_tokens\":321"),
        "missing SMENOS_REFEREE_MAX_OUTPUT_TOKENS: {raw_ant_req}"
    );
    let s1_json: Value = serde_json::from_slice(&out_s1.stdout).expect("s1 json");
    assert_eq!(s1_json["actions"][0]["kind"], json!("warn_agent"));

    let (sock_unconfirmed, t_unconfirmed) = serve_once("ant2.sock", ant_resp.clone());
    let out_unconfirmed = run_script(
        base_input(0, 0, peer_visible.clone()),
        &[
            (
                "SMENOS_PROXY_SOCKET",
                sock_unconfirmed.to_str().expect("utf8"),
            ),
            ("SMENOS_REFEREE_MODEL", "claude-test"),
            ("SMENOS_REFEREE_PROVIDER", "anthropic"),
        ],
    );
    let _ = t_unconfirmed.join().expect("join ant2");
    assert!(out_unconfirmed.status.success());
    let unconf_json: Value = serde_json::from_slice(&out_unconfirmed.stdout).expect("unconf json");
    assert_eq!(
        unconf_json["actions"][0]["kind"],
        json!("warn_agent"),
        "must not escalate to reset_leg until supervisor confirms warning delivery"
    );

    let (sock_s2, t_s2) = serve_once("ant3.sock", ant_resp);
    let out_s2 = run_script(
        base_input(0, 1, peer_visible),
        &[
            ("SMENOS_PROXY_SOCKET", sock_s2.to_str().expect("utf8")),
            ("SMENOS_REFEREE_MODEL", "claude-test"),
            ("SMENOS_REFEREE_PROVIDER", "anthropic"),
        ],
    );
    let _ = t_s2.join().expect("join ant3");
    assert!(out_s2.status.success());
    let s2_json: Value = serde_json::from_slice(&out_s2.stdout).expect("s2 json");
    assert_eq!(s2_json["actions"][0]["kind"], json!("reset_leg"));
}

#[test]
fn single_direction_blind_ban_enforced_past_256_slots() {
    let swarm = Swarm::new(&["exit 0"]);
    let pkg = swarm.root.join("sd-pkg");
    let init = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["init-package", pkg.to_str().expect("utf8")])
        .output()
        .expect("init-package");
    assert!(init.status.success());
    let run_dir = swarm.root.join("big-run");
    std::fs::create_dir_all(&run_dir).expect("mkdir big-run");
    std::fs::write(
        run_dir.join("config.json"),
        json!({
            "package": pkg,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 100.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 },
            "agents": [
                { "count": 257, "baton": "seed" },
                { "count": 3, "baton": "blind" }
            ]
        })
        .to_string(),
    )
    .expect("write big config");
    let chk = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check", run_dir.to_str().expect("utf8")])
        .output()
        .expect("check");
    assert!(
        !chk.status.success(),
        "single-direction blind slot past 256 must fail check"
    );
    assert!(
        String::from_utf8_lossy(&chk.stderr).contains("single-direction"),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );
}

#[test]
fn swarm_stop_run_invalidated_by_modify_alone_blocked_by_unsettled_and_suppresses_warns_resets() {
    let swarm_ref_py = r#"
import json, os, pathlib, sys
data = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
call_file = state_dir / "n"
n = int(call_file.read_text()) + 1 if call_file.exists() else 1
call_file.write_text(str(n))
if n == 1:
    (state_dir / "in_flight_1").write_text("1")
    while not (state_dir / "release_1").exists():
        pass
    print(json.dumps({"actions": [{"kind": "stop_run", "reason": "stale after modify"}]}))
elif n == 2:
    print(json.dumps({"actions": [{"kind": "stop_run", "reason": "blocked by unsettled"}]}))
else:
    print(json.dumps({"actions": [
        {"kind": "warn_agent", "agent": 1, "message": "SHOULD_BE_SUPPRESSED"},
        {"kind": "reset_leg", "agent": 1, "reason": "should be suppressed"},
        {"kind": "stop_run", "reason": "clean terminal stop"}
    ]}))
"#;
    let judge_cmd = r#"python3 -c 'import json, pathlib, sys; root = pathlib.Path(sys.argv[1]); (root / "judge_started").write_text("1");
while not (root / "judge_release").exists(): pass
print(json.dumps({"status":"valid","score":5.0,"feedback":"ok"}))' "$SMENOS_RUN/..""#;

    let swarm = Swarm::new(&[r#"
for t in 1 2; do printf '{"event":"tool","command":"m_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
await test -e "$ROOT/do_sub"
echo 5 > answer
n=$(submit answer)
await test -e "$ROOT/judge_started"
for t in 3 4; do printf '{"event":"tool","command":"u_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
await judged "$n"
await test -e "$ROOT/do_final"
for t in 5 6; do printf '{"event":"tool","command":"f_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": judge_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/stop_cases.py\"",
            "scope": "swarm",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0));
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/stop_cases.py"), swarm_ref_py)
        .expect("write stop_cases.py");

    let mut child = swarm.spawn();
    let state_dir = swarm.run.join("referee-state/swarm");
    wait_for("swarm check 1 in flight", || {
        state_dir.join("in_flight_1").exists()
    });
    assert!(
        swarm
            .command("modify")
            .args(["1", "--message", "modify alone invalidates stop_run"])
            .output()
            .expect("modify")
            .status
            .success()
    );
    std::fs::write(state_dir.join("release_1"), "").expect("release 1");
    wait_for("swarm check 1 settled stale after modify alone", || {
        swarm.events_named("referee_check").len() == 1
    });
    let ev1 = &swarm.events_named("referee_check")[0];
    assert_eq!(ev1["stale_discarded"], json!(true), "{ev1}");
    assert!(ev1.get("stop_reason").is_none(), "{ev1}");
    assert!(swarm.events_named("end").is_empty());

    std::fs::write(swarm.root.join("do_sub"), "").expect("start submission");
    wait_for("swarm check 2 blocked by unsettled submission", || {
        swarm.events_named("referee_check").len() == 2
    });
    let ev2 = &swarm.events_named("referee_check")[1];
    assert_eq!(ev2["stale_discarded"], json!(true), "{ev2}");
    assert!(ev2.get("stop_reason").is_none(), "{ev2}");
    assert!(swarm.events_named("end").is_empty());

    std::fs::write(swarm.root.join("judge_release"), "").expect("release judge");
    wait_for("submission 1 judged", || {
        !swarm.events_named("result").is_empty()
    });
    std::fs::write(swarm.root.join("do_final"), "").expect("trigger final check");
    exited(&mut child);
    swarm.wait_end("stalled");

    let ref_evs = swarm.events_named("referee_check");
    assert_eq!(ref_evs.len(), 3, "{ref_evs:?}");
    assert_eq!(ref_evs[2]["stale_discarded"], json!(true), "{}", ref_evs[2]);
    assert_eq!(ref_evs[2]["stop_reason"], json!("clean terminal stop"));
    assert!(ref_evs[2].get("warned_agents").is_none(), "{}", ref_evs[2]);
    assert!(swarm.events_named("leg_reset").is_empty());
    let has_warn = std::fs::read_dir(swarm.run.join("agents/1/inbox"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("referee-warn"));
    assert!(
        !has_warn,
        "accepted stop_run must suppress co-returned warn_agent"
    );
    assert!(
        !swarm.run.join("referee").exists(),
        "referee scratch dir must be swept on completion"
    );
}

#[test]
fn anthropic_referee_model_exports_max_output_tokens_only_when_configured() {
    let (port, _) = spawn_concurrent_mock_model_server(|_, _| {
        (
            200,
            "application/json",
            json!({
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            })
            .to_string(),
        )
    });
    let ref_py = r#"
import json, os, pathlib, sys
_ = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
n_file = state_dir / "n"
n = int(n_file.read_text()) + 1 if n_file.exists() else 1
n_file.write_text(str(n))
(state_dir / f"env_{n}.json").write_text(json.dumps({
    "has_max_out": "SMENOS_REFEREE_MAX_OUTPUT_TOKENS" in os.environ,
    "max_out": os.environ.get("SMENOS_REFEREE_MAX_OUTPUT_TOKENS"),
}))
print(json.dumps({"actions": []}))
"#;
    let swarm = Swarm::new(&[r#"
if [ ! -f "$ROOT/p1" ]; then
    touch "$ROOT/p1"
    for t in 1 2; do printf '{"event":"tool","command":"a_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
    idle
fi
for t in 3 4; do printf '{"event":"tool","command":"b_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/env_check.py\"",
            "scope": "slot",
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with(
        "referee_model",
        json!({
            "provider": "anthropic",
            "account": "ant-ref",
            "model": "claude-opus-4-6",
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 }
        }),
    );
    swarm.add_account(
        "ant-ref",
        r#"{"provider":"anthropic","api_key":"sk-ant-ref"}"#,
    );
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/env_check.py"), ref_py).expect("write env_check.py");

    let mut c1 = swarm.spawn();
    wait_for("part 1 referee check done", || {
        swarm.events_named("referee_check").len() == 1
    });
    signal(&c1, "TERM");
    exited(&mut c1);
    swarm.wait_end("interrupted");

    let env1: Value =
        serde_json::from_str(&read(&swarm.run.join("referee-state/slot-1/env_1.json")))
            .expect("env_1");
    assert_eq!(env1["has_max_out"], json!(false), "{env1}");

    let swarm2 = swarm.with(
        "referee_model",
        json!({
            "provider": "anthropic",
            "account": "ant-ref",
            "model": "claude-opus-4-6",
            "max_output_tokens": 777,
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 }
        }),
    );
    let mut c2 = swarm2.start("continue");
    wait_for("part 2 referee check done", || {
        swarm2.events_named("referee_check").len() == 2
    });
    signal(&c2, "TERM");
    exited(&mut c2);
    wait_for("part 2 end", || swarm2.events_named("end").len() == 2);

    let env2: Value =
        serde_json::from_str(&read(&swarm2.run.join("referee-state/slot-1/env_2.json")))
            .expect("env_2");
    assert_eq!(env2["has_max_out"], json!(true), "{env2}");
    assert_eq!(env2["max_out"], json!("777"), "{env2}");
}

#[test]
fn continue_replays_referee_warn_count_slot_timer_prior_leg_tools_and_dedupes_waiting_cap_modify() {
    let ref_py = r#"
import json, os, pathlib, sys
data = json.load(sys.stdin)
state_dir = pathlib.Path(os.environ["SMENOS_REFEREE_STATE"])
n_file = state_dir / "n"
n = int(n_file.read_text()) + 1 if n_file.exists() else 1
n_file.write_text(str(n))
(state_dir / f"seen_{n}.json").write_text(json.dumps({
    "leg": data["leg"],
    "tool_calls": data["tool_calls"],
    "referee_warn_count": data["referee_warn_count"],
}))
if data["leg"] == 1 and data["referee_warn_count"] == 0:
    print(json.dumps({"actions": [{"kind": "warn_agent", "agent": 1, "message": "strike one"}]}))
elif data["leg"] == 1 and data["referee_warn_count"] >= 1:
    print(json.dumps({"actions": [{"kind": "reset_leg", "agent": 1, "reason": "strike two"}]}))
else:
    print(json.dumps({"actions": []}))
"#;
    let swarm = Swarm::new(&[r#"
if [ ! -f "$ROOT/p1" ]; then
    touch "$ROOT/p1"
    for t in 1 2; do printf '{"event":"tool","command":"w_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
    idle
fi
if [ -f "$ROOT/p3" ] && [ ! -f "$ROOT/p3_done" ]; then
    touch "$ROOT/p3_done"
    for t in 1 2; do printf '{"event":"tool","command":"l2_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
fi
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "echo '{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"ok\"}'",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": {
            "command": "python3 \"$PACKAGE/referee/replay_slot.py\"",
            "scope": "slot",
            "every_seconds": 30,
            "check_every_turns": 2,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0));
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(swarm.package.join("referee/replay_slot.py"), ref_py)
        .expect("write replay_slot.py");

    let mut c1 = swarm.spawn();
    wait_for("part 1 strike one warning delivered", || {
        swarm.events_named("referee_check").len() == 1
    });
    signal(&c1, "TERM");
    exited(&mut c1);
    swarm.wait_end("interrupted");
    let rc0 = &swarm.events_named("referee_check")[0];
    assert_eq!(rc0["warned_agents"], json!([1]), "{rc0}");

    let journal_path = swarm.run.join("journal.jsonl");
    let mut lines: Vec<Value> = read(&journal_path)
        .lines()
        .map(|l| serde_json::from_str(l).expect("parse journal line"))
        .collect();
    let end_idx = lines.len() - 1;
    let end_at = lines[end_idx]["at"].as_u64().expect("end at");
    for line in &mut lines[..end_idx] {
        let old_at = line["at"].as_u64().expect("at");
        line["at"] = json!(old_at.saturating_sub(40));
    }
    lines[end_idx]["at"] = json!(end_at);
    let rewritten = lines
        .iter()
        .map(|v| serde_json::to_string(v).expect("ser"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&journal_path, rewritten).expect("rewrite journal");

    let mut c2 = swarm.start("continue");
    wait_for(
        "part 2 triggered immediately via replayed slot timer and escalated on replayed warn count",
        || {
            swarm.events_named("referee_check").len() >= 2
                && swarm.events_named("leg_reset").len() == 1
        },
    );
    signal(&c2, "TERM");
    exited(&mut c2);
    wait_for("part 2 end", || {
        swarm.events_named("end").len() == 2
            && !swarm.run.join("control.sock").exists()
            && std::fs::File::open(&swarm.run).is_ok_and(|dir| dir.try_lock().is_ok())
    });

    let seen2: Value =
        serde_json::from_str(&read(&swarm.run.join("referee-state/slot-1/seen_2.json")))
            .expect("seen_2");
    assert_eq!(seen2["leg"], json!(1));
    assert_eq!(seen2["referee_warn_count"], json!(1), "{seen2}");
    let reset0 = &swarm.events_named("leg_reset")[0];
    assert_eq!(reset0["reason"], json!("referee"));
    assert_eq!(reset0["tool_calls"], json!(2), "{reset0}");

    std::fs::write(swarm.root.join("p3"), "").expect("arm p3");
    let swarm3 = swarm.with(
        "referee",
        json!({
            "command": "python3 -c 'import json, sys; _ = json.load(sys.stdin); print(json.dumps({\"actions\": []}))'",
            "scope": "swarm",
            "every_seconds": 3600,
            "check_every_turns": 4,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }),
    );
    let mut c3 = swarm3.start("continue");
    wait_for(
        "part 3 swarm check triggered using replayed prior_legs_tool_calls",
        || {
            swarm3
                .events_named("referee_check")
                .iter()
                .any(|ev| ev["trigger"] == "swarm" && ev["tool_calls"] == json!(4))
        },
    );
    signal(&c3, "TERM");
    exited(&mut c3);
    wait_for("part 3 end", || swarm3.events_named("end").len() == 3);

    let swarm_judge = r#"python3 -c 'import json, pathlib, sys; root = pathlib.Path(sys.argv[1]); (root / "j_started").write_text("1");
while not (root / "j_release").exists(): pass
print(json.dumps({"status":"valid","score":2.0,"feedback":"ok"}))' "$SMENOS_RUN/..""#;
    let cap_swarm = Swarm::new(&[r#"
if [ ! -f "$ROOT/leg1" ]; then
    touch "$ROOT/leg1"
    echo 2 > answer
    n=$(submit answer)
    await test -e "$ROOT/j_started"
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    idle
fi
cat "$session"/inbox/*-modified.md > "$ROOT/leg2_notice.tmp"
mv "$ROOT/leg2_notice.tmp" "$ROOT/leg2_notice.txt"
idle
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": swarm_judge,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        },
        "referee": "relay"
    }))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with("leg_dollars", json!(0.5));

    let mut cap_child = cap_swarm.spawn();
    wait_for("agent_waiting_cap emitted", || {
        cap_swarm.events_named("agent_waiting_cap").len() == 1
    });
    assert!(
        cap_swarm
            .command("modify")
            .args(["1", "--restart", "--message", "carry into leg 2"])
            .output()
            .expect("modify restart while waiting cap")
            .status
            .success()
    );
    assert_eq!(
        cap_swarm.events_named("agent_waiting_cap").len(),
        1,
        "modify --restart while already waiting on same cap reason must not emit duplicate agent_waiting_cap"
    );
    std::fs::write(cap_swarm.root.join("j_release"), "").expect("release judge");
    wait_for("leg 2 received carried notice after reset", || {
        cap_swarm.root.join("leg2_notice.txt").exists()
    });
    assert_eq!(
        read(&cap_swarm.root.join("leg2_notice.txt")),
        "carry into leg 2\n"
    );
    signal(&cap_child, "TERM");
    exited(&mut cap_child);
    cap_swarm.wait_end("interrupted");
}
