use serde_json::{Value, json};
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

pub const FRONTIER_JUDGE: &str = r#"cat answer"#;
pub const MEASURE_JUDGE: &str = r#"cat answer"#;

pub struct Harness {
    pub root: PathBuf,
    pub run: PathBuf,
    pub package: PathBuf,
    config_dir: PathBuf,
    agent_program: PathBuf,
    pub config: Value,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn must<T, E: std::fmt::Display>(res: Result<T, E>, ctx: &str) -> T {
    match res {
        Ok(val) => val,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

pub fn must_some<T>(opt: Option<T>, ctx: &str) -> T {
    match opt {
        Some(val) => val,
        None => panic!("{ctx}: missing value"),
    }
}

pub fn read_string(path: &Path) -> String {
    must(
        std::fs::read_to_string(path),
        &format!("read {}", path.display()),
    )
}

pub fn read_json(path: &Path) -> Value {
    let raw = read_string(path);
    must(
        serde_json::from_str(&raw),
        &format!("parse json {}", path.display()),
    )
}

pub fn write_bytes(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        must(
            std::fs::create_dir_all(parent),
            &format!("mkdir {}", parent.display()),
        );
    }
    must(
        std::fs::write(path, data),
        &format!("write {}", path.display()),
    );
}

impl Harness {
    pub fn new(agent_bodies: &[&str], manifest_spec: Value) -> Self {
        let tmp_base = must(
            Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
            "canonicalize CARGO_TARGET_TMPDIR",
        );
        let root = tmp_base.join(format!(
            "baton-sim-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let run = root.join("run");
        let package = root.join("package");
        let config_dir = root.join("smenos-config");
        let openai_dir = config_dir.join("accounts/openai");
        for dir in [&run, &package, &openai_dir] {
            must(
                std::fs::create_dir_all(dir),
                &format!("create {}", dir.display()),
            );
        }
        write_bytes(&package.join("brief.md"), b"Optimize the objective.\n");
        write_bytes(
            &openai_dir.join("auth.json"),
            br#"{"provider":"openai-responses","api_key":"sk-test-sim"}"#,
        );
        write_bytes(
            &package.join("manifest.json"),
            manifest_spec.to_string().as_bytes(),
        );

        let waiter = root.join("await_judged.py");
        write_bytes(
            &waiter,
            br#"import ctypes, os, subprocess, sys
target = sys.argv[1] + "\t"
def done():
    out = subprocess.check_output(["results"], text=True)
    return any(line.startswith(target) for line in out.splitlines())
if not done():
    libc = ctypes.CDLL("libc.so.6")
    fd = libc.inotify_init()
    inbox = os.path.join(os.environ["SMENOS_SESSION"], "inbox")
    libc.inotify_add_watch(fd, inbox.encode(), 0x3FC)
    while not done():
        os.read(fd, 4096)
    os.close(fd)
"#,
        );

        let mut script = format!(
            "#!/bin/sh\n\
             session=$2\n\
             cd \"$session/work\" || exit 9\n\
             await_judged() {{ python3 \"{}\" \"$1\"; }}\n\
             trap 'rc=$?; if [ \"$rc\" -eq 1 ] && [ -d \"$session\" ]; then printf '\\''{{\"event\":\"tool\",\"command\":\"true\",\"exit\":0}}\\n{{\"event\":\"end\",\"reason\":\"failed\",\"fatal\":true}}\\n'\\'' >> \"$session/journal.jsonl\"; fi; exit \"$rc\"' EXIT\n\
             case \"$SMENOS_AGENT\" in\n",
            waiter.display()
        );
        for (idx, body) in agent_bodies.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", idx + 1));
        }
        script.push_str("esac\n");
        let agent_program = root.join("agent.sh");
        write_bytes(&agent_program, script.as_bytes());
        must(
            std::fs::set_permissions(&agent_program, std::fs::Permissions::from_mode(0o755)),
            "chmod agent.sh",
        );
        let agents_len = if agent_bodies.is_empty() {
            1
        } else {
            agent_bodies.len()
        };
        let config = json!({
            "package": package,
            "agents": agents_len,
            "model": "sim-model",
            "reasoning_effort": "high",
            "minutes": 5.0,
            "budget_dollars": 25.0,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "api_base": "https://model.invalid",
            "bash_timeout_seconds": 60
        });
        write_bytes(&run.join("config.json"), config.to_string().as_bytes());
        Self {
            root,
            run,
            package,
            config_dir,
            agent_program,
            config,
        }
    }

    pub fn cmd(&self, subcommand: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
        command.env("SMENOS_CONFIG_DIR", &self.config_dir);
        command.env("SMENOS_TEST_AGENT_PROGRAM", &self.agent_program);
        command.env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0");
        command.arg(subcommand);
        command
    }

    pub fn run_to_end(&self, subcommand: &str) -> Output {
        write_bytes(
            &self.run.join("config.json"),
            self.config.to_string().as_bytes(),
        );
        let out = must(
            self.cmd(subcommand)
                .arg(&self.run)
                .stdin(Stdio::null())
                .output(),
            subcommand,
        );
        assert!(
            out.status.success(),
            "{subcommand} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    pub fn results_json(&self) -> Vec<Value> {
        let out = must(
            self.cmd("results")
                .arg(&self.run)
                .arg("--json")
                .stdin(Stdio::null())
                .output(),
            "smenos results --json",
        );
        assert!(
            out.status.success(),
            "results --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = must(
            serde_json::from_slice(&out.stdout),
            "parse results --json array",
        );
        must_some(parsed.as_array(), "results array").clone()
    }

    pub fn status_json(&self) -> Value {
        let out = must(
            self.cmd("status")
                .arg(&self.run)
                .arg("--json")
                .stdin(Stdio::null())
                .output(),
            "smenos status --json",
        );
        assert!(
            out.status.success(),
            "status --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        must(serde_json::from_slice(&out.stdout), "parse status --json")
    }
}

pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn range_usize(&mut self, upper: usize) -> usize {
        assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    pub fn next_f64_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1_u64 << 53) as f64))
    }
}

pub fn sim_strictly_dominates(a: &[f64], b: &[f64], higher: &[bool]) -> bool {
    let mut any_better = false;
    for ((&av, &bv), &is_higher) in a.iter().zip(b.iter()).zip(higher.iter()) {
        let (ge, gt) = if is_higher {
            (av >= bv, av > bv)
        } else {
            (av <= bv, av < bv)
        };
        if !ge {
            return false;
        }
        if gt {
            any_better = true;
        }
    }
    any_better
}

pub fn sim_covers_within_eps(a: &[f64], b: &[f64], higher: &[bool], eps: &[f64]) -> bool {
    for (((&av, &bv), &is_higher), &e) in a.iter().zip(b.iter()).zip(higher.iter()).zip(eps.iter())
    {
        let improves = if is_higher {
            bv > av && (bv - av) > e
        } else {
            bv < av && (av - bv) > e
        };
        if improves {
            return false;
        }
    }
    true
}

pub fn write_snapshot_and_query_standing(
    harness: &Harness,
    objective: Value,
    entries: &[(u64, u32, Value)],
) -> HashSet<u64> {
    let _ = std::fs::remove_dir_all(harness.run.join("results"));
    must(
        std::fs::create_dir_all(harness.run.join("results")),
        "mkdir results",
    );
    let manifest = json!({
        "objective": objective,
        "judge": {
            "sandbox": "none",
            "command": FRONTIER_JUDGE,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        }
    });
    write_bytes(
        &harness.package.join("manifest.json"),
        manifest.to_string().as_bytes(),
    );
    let mut journal = String::from(
        "{\"event\":\"start\",\"at\":1000,\"agents\":3,\"sandbox\":\"none\",\"agent_epochs\":[],\"names\":[null,null,null]}\n",
    );
    for (id, agent, result_val) in entries {
        journal.push_str(&format!(
            "{{\"event\":\"submission\",\"number\":{id},\"agent\":{agent},\"leg\":1,\"leg_number\":{id},\"at\":{}}}\n",
            1000 + id
        ));
        let mut ev = result_val.clone();
        ev["event"] = json!("result");
        journal.push_str(&ev.to_string());
        journal.push('\n');
        write_bytes(
            &harness.run.join(format!("results/{agent}/{id}.json")),
            result_val.to_string().as_bytes(),
        );
    }
    journal.push_str("{\"event\":\"end\",\"reason\":\"agents_ended\",\"at\":9999}\n");
    write_bytes(&harness.run.join("journal.jsonl"), journal.as_bytes());

    let parsed = harness.results_json();
    let mut standing = HashSet::new();
    for item in &parsed {
        if !item["standing"].is_null() {
            assert_eq!(
                item["verdict"], "valid",
                "non-valid result marked on active baton: {item}"
            );
            standing.insert(must_some(item["id"].as_u64(), "standing id"));
        }
    }
    standing
}

pub fn mutant_valid_only_record(
    entries: &[(u64, f64, Option<u64>)],
    min_delta: f64,
) -> Option<u64> {
    let mut best: Option<(u64, f64)> = None;
    for &(id, score, withdrawn_by) in entries {
        if withdrawn_by.is_some() {
            continue;
        }
        if best.is_none_or(|(_, held)| score > held + min_delta) {
            best = Some((id, score));
        }
    }
    best.map(|(id, _)| id)
}

pub fn mutant_nadir_infinity_3d_evict(points: &[(u64, [f64; 3])]) -> Vec<u64> {
    let len = points.len();
    let mut dist = vec![0.0_f64; len];
    let mut prot = vec![false; len];
    for axis in 0..3 {
        let mut order: Vec<usize> = (0..len).collect();
        order.sort_by(|&a, &b| {
            points[b].1[axis]
                .total_cmp(&points[a].1[axis])
                .then_with(|| points[a].0.cmp(&points[b].0))
        });
        prot[order[0]] = true;
        let span = (points[order[0]].1[axis] - points[order[len - 1]].1[axis]).abs();
        if span > 0.0 {
            dist[order[0]] = f64::INFINITY;
            dist[order[len - 1]] = f64::INFINITY;
            for k in 1..(len - 1) {
                let idx = order[k];
                if !dist[idx].is_infinite() {
                    dist[idx] +=
                        (points[order[k + 1]].1[axis] - points[order[k - 1]].1[axis]).abs() / span;
                }
            }
        }
    }
    let any_unprot = prot.iter().any(|&p| !p);
    let rm = must_some(
        (0..len)
            .filter(|&i| !any_unprot || !prot[i])
            .min_by(|&a, &b| {
                dist[a]
                    .total_cmp(&dist[b])
                    .then_with(|| points[b].0.cmp(&points[a].0))
            }),
        "mutant remove idx",
    );
    points
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != rm)
        .map(|(_, &(id, _))| id)
        .collect()
}

pub fn mutant_offline_thin_2d(points: &[(u64, [f64; 2])], eps: f64, cap: usize) -> Vec<u64> {
    let mut active: Vec<(u64, [f64; 2])> = Vec::new();
    for &(id, pt) in points {
        if active
            .iter()
            .any(|&(_, ex)| ex[0] + eps >= pt[0] && ex[1] + eps >= pt[1])
        {
            continue;
        }
        active.retain(|&(_, ex)| {
            !((pt[0] >= ex[0] && pt[1] >= ex[1]) && (pt[0] > ex[0] || pt[1] > ex[1]))
        });
        active.push((id, pt));
    }
    while active.len() > cap {
        let len = active.len();
        let mut dist = vec![0.0_f64; len];
        let mut prot = vec![false; len];
        for axis in 0..2 {
            let mut order: Vec<usize> = (0..len).collect();
            order.sort_by(|&a, &b| {
                active[b].1[axis]
                    .total_cmp(&active[a].1[axis])
                    .then_with(|| active[a].0.cmp(&active[b].0))
            });
            prot[order[0]] = true;
            let span = (active[order[0]].1[axis] - active[order[len - 1]].1[axis]).abs();
            if span > 0.0 {
                dist[order[0]] = f64::INFINITY;
                for k in 1..(len - 1) {
                    let idx = order[k];
                    if !dist[idx].is_infinite() {
                        dist[idx] += (active[order[k + 1]].1[axis] - active[order[k - 1]].1[axis])
                            .abs()
                            / span;
                    }
                }
                let last_idx = order[len - 1];
                if !dist[last_idx].is_infinite() {
                    dist[last_idx] +=
                        (active[last_idx].1[axis] - active[order[len - 2]].1[axis]).abs() / span;
                }
            }
        }
        let any_unprot = prot.iter().any(|&p| !p);
        let rm = must_some(
            (0..len)
                .filter(|&i| !any_unprot || !prot[i])
                .min_by(|&a, &b| {
                    dist[a]
                        .total_cmp(&dist[b])
                        .then_with(|| active[b].0.cmp(&active[a].0))
                }),
            "offline remove",
        );
        active.remove(rm);
    }
    active.into_iter().map(|(id, _)| id).collect()
}
