use crate::auth::{validate_account_name, validate_and_canonicalize_account_auth};
use crate::cli::{
    CHECK_USAGE, INIT_PACKAGE_USAGE, INIT_RUN_USAGE, parse_positive_f64, parse_positive_usize,
    parse_prices_flag, parse_provider_flag, split_flag, take_flag_value,
};
use crate::config::{
    BRIEF_FILE_NAME, CONFIG_FILE_NAME, Config, Direction, JUDGE_DIRECTORY_NAME, Judge,
    MANIFEST_FILE_NAME, ModelSpec, Objective, PUBLIC_DIRECTORY_NAME, Package, Prices, Provider,
    REFEREE_DIRECTORY_NAME, RefereeSpec, Requires, SECONDS_PER_MINUTE, SandboxMode,
    WORKSPACE_DIRECTORY_NAME, directory_create, duration_fits_instant, relative_package_hint,
    relative_path_between, resolve_cli_path,
};
use crate::fs_safe::{
    file_write_atomic, is_real_dir_nofollow, is_regular_file, path_exists_nofollow,
    read_regular_nofollow_optional, sorted_dir_children_safe,
};
use crate::sandbox::{
    Bwrap, OomPolicy, PACKAGE_INSIDE, ResourceLimit, is_bwrap_reserved_path,
    package_binds_for_judge, package_binds_for_referee, resolve_via_existing_ancestor,
};
use crate::session_dir::paths_overlap;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

const JUDGE_SCRIPT_FILE_NAME: &str = "judge.py";
const REFEREE_SCRIPT_FILE_NAME: &str = "plateau.py";
const DEFAULT_JUDGE_TIME_LIMIT_SECONDS: u64 = 30;
const DEFAULT_JUDGE_MEMORY_BYTES: u64 = 536_870_912;
const DEFAULT_INIT_AGENTS: u32 = 4;
const DEFAULT_INIT_MINUTES: f64 = 30.0;
const DEFAULT_INIT_BUDGET_DOLLARS: f64 = 25.0;
const MAX_CHECK_RENDERED_SLOTS: u32 = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScaffoldObjective {
    SingleDirection,
    ParetoFrontier,
    Catalog,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScaffoldReferee {
    Relay,
    Plateau,
}

fn brief_template(objective: ScaffoldObjective) -> &'static str {
    match objective {
        ScaffoldObjective::SingleDirection => {
            "# Problem\n\nFind a number `value` in `[-1000, 1000]` that maximizes the judge's bounded objective score (replace this starter task with your own problem and judge).\n\n## Submission\n\nWrite `solution.json` in your working directory containing `{\"value\": <number>}` and submit it:\n\n```sh\nsubmit solution.json\n```\n"
        }
        ScaffoldObjective::ParetoFrontier => {
            "# Problem\n\nDescribe the multi-objective tradeoff and constraints here.\n\n## Submission\n\nWrite `solution.json` in your working directory containing `{\"quality\": <number>, \"cost\": <number>}` and submit it:\n\n```sh\nsubmit solution.json\n```\n"
        }
        ScaffoldObjective::Catalog => {
            "# Problem\n\nDescribe the target system and closed milestone keys (`auth/bypass`, `finding/example`).\n\n## Submission\n\nWrite `finding.json` in your working directory containing `{\"key\": \"<canonical-key>\", \"summary\": \"...\"}` and submit it:\n\n```sh\nsubmit finding.json\n```\n"
        }
    }
}

fn manifest_json_template(objective: ScaffoldObjective, referee: ScaffoldReferee) -> Value {
    let (default_baton, objective_val) = match objective {
        ScaffoldObjective::SingleDirection => (
            "seed",
            json!({
                "kind": "single-direction",
                "direction": "higher",
            }),
        ),
        ScaffoldObjective::ParetoFrontier => (
            "seed",
            json!({
                "kind": "pareto-frontier",
                "metrics": {
                    "quality": { "direction": "higher", "min_delta": 0.5 },
                    "cost": { "direction": "lower", "min_delta": 0.5 },
                },
                "max_entries": 12,
            }),
        ),
        ScaffoldObjective::Catalog => (
            "observe",
            json!({
                "kind": "catalog",
            }),
        ),
    };
    let referee_val = match referee {
        ScaffoldReferee::Relay => json!("relay"),
        ScaffoldReferee::Plateau => json!({
            "command": "python3 \"$PACKAGE/referee/plateau.py\"",
            "scope": "slot",
            "check_every_turns": 25,
            "sandbox": "bwrap",
            "time_limit_seconds": 60,
            "memory_bytes": 536_870_912,
        }),
    };
    json!({
        "roles": {
            "solver": default_baton,
        },
        "objective": objective_val,
        "judge": {
            "command": "python3 \"$PACKAGE/judge/judge.py\"",
            "concurrency": 1,
            "sandbox": "bwrap",
            "time_limit_seconds": DEFAULT_JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_JUDGE_MEMORY_BYTES,
        },
        "referee": referee_val,
    })
}

fn plateau_referee_py_template() -> &'static str {
    concat!(
        "import http.client\n",
        "import json\n",
        "import os\n",
        "import pathlib\n",
        "import socket\n",
        "import sys\n",
        "\n",
        "MAX_RESPONSE_BYTES = 1024 * 1024\n",
        "DEFAULT_MAX_OUTPUT_TOKENS = 1024\n",
        "\n",
        "\n",
        "def fail(message):\n",
        "    sys.stderr.write(f\"plateau referee error: {message}\\n\")\n",
        "    sys.exit(1)\n",
        "\n",
        "\n",
        "class UnixHTTPConnection(http.client.HTTPConnection):\n",
        "    def __init__(self, sock_path, timeout=50):\n",
        "        super().__init__(\"localhost\", timeout=timeout)\n",
        "        self.sock_path = sock_path\n",
        "\n",
        "    def connect(self):\n",
        "        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
        "        sock.settimeout(self.timeout)\n",
        "        sock.connect(self.sock_path)\n",
        "        self.sock = sock\n",
        "\n",
        "\n",
        "def parse_max_output_tokens():\n",
        "    raw = os.environ.get(\"SMENOS_REFEREE_MAX_OUTPUT_TOKENS\")\n",
        "    if raw is None or not raw.strip():\n",
        "        return None\n",
        "    try:\n",
        "        val = int(raw.strip())\n",
        "    except ValueError:\n",
        "        fail(f\"invalid SMENOS_REFEREE_MAX_OUTPUT_TOKENS: {raw!r}\")\n",
        "    if val <= 0:\n",
        "        fail(f\"SMENOS_REFEREE_MAX_OUTPUT_TOKENS must be positive, got {val}\")\n",
        "    return val\n",
        "\n",
        "\n",
        "def query_model(sock_path, prompt):\n",
        "    model = os.environ.get(\"SMENOS_REFEREE_MODEL\")\n",
        "    if not model:\n",
        "        fail(\"SMENOS_PROXY_SOCKET is set without SMENOS_REFEREE_MODEL\")\n",
        "    provider = os.environ.get(\"SMENOS_REFEREE_PROVIDER\", \"openai-responses\")\n",
        "    max_out = parse_max_output_tokens()\n",
        "    headers = {\"Content-Type\": \"application/json\"}\n",
        "    if provider == \"anthropic\":\n",
        "        path = \"/messages\"\n",
        "        headers[\"anthropic-version\"] = \"2023-06-01\"\n",
        "        body = {\n",
        "            \"model\": model,\n",
        "            \"max_tokens\": max_out if max_out is not None else DEFAULT_MAX_OUTPUT_TOKENS,\n",
        "            \"messages\": [{\"role\": \"user\", \"content\": prompt}],\n",
        "        }\n",
        "    elif provider == \"openrouter\":\n",
        "        path = \"/chat/completions\"\n",
        "        body = {\"model\": model, \"messages\": [{\"role\": \"user\", \"content\": prompt}]}\n",
        "        if max_out is not None:\n",
        "            body[\"max_tokens\"] = max_out\n",
        "    else:\n",
        "        path = \"/responses\"\n",
        "        body = {\"model\": model, \"store\": False, \"input\": [{\"role\": \"user\", \"content\": prompt}]}\n",
        "        if max_out is not None:\n",
        "            body[\"max_output_tokens\"] = max_out\n",
        "    conn = UnixHTTPConnection(sock_path)\n",
        "    try:\n",
        "        conn.request(\"POST\", path, body=json.dumps(body).encode(\"utf-8\"), headers=headers)\n",
        "        resp = conn.getresponse()\n",
        "        raw_bytes = resp.read(MAX_RESPONSE_BYTES + 1)\n",
        "    except (http.client.HTTPException, OSError, TimeoutError) as exc:\n",
        "        fail(f\"proxy request failed: {exc}\")\n",
        "    finally:\n",
        "        conn.close()\n",
        "    if len(raw_bytes) > MAX_RESPONSE_BYTES:\n",
        "        fail(f\"proxy response exceeded {MAX_RESPONSE_BYTES} bytes\")\n",
        "    try:\n",
        "        raw = raw_bytes.decode(\"utf-8\")\n",
        "    except UnicodeDecodeError as exc:\n",
        "        fail(f\"proxy response is not UTF-8: {exc}\")\n",
        "    if resp.status < 200 or resp.status >= 300:\n",
        "        fail(f\"proxy returned HTTP {resp.status}: {raw[:240].strip()}\")\n",
        "    if not raw.strip():\n",
        "        fail(\"proxy returned empty response body\")\n",
        "    try:\n",
        "        data = json.loads(raw)\n",
        "    except json.JSONDecodeError as exc:\n",
        "        fail(f\"proxy response is not valid JSON: {exc}\")\n",
        "    if not isinstance(data, dict):\n",
        "        fail(\"proxy response JSON must be an object\")\n",
        "    if provider == \"anthropic\":\n",
        "        blocks = data.get(\"content\")\n",
        "        if not isinstance(blocks, list):\n",
        "            fail(\"anthropic response missing content list\")\n",
        "        text = \"\".join(\n",
        "            b.get(\"text\", \"\")\n",
        "            for b in blocks\n",
        "            if isinstance(b, dict) and b.get(\"type\") == \"text\" and isinstance(b.get(\"text\"), str)\n",
        "        )\n",
        "    elif provider == \"openrouter\":\n",
        "        choices = data.get(\"choices\")\n",
        "        if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):\n",
        "            fail(\"openrouter response missing choices\")\n",
        "        msg = choices[0].get(\"message\")\n",
        "        text = msg.get(\"content\", \"\") if isinstance(msg, dict) and isinstance(msg.get(\"content\"), str) else \"\"\n",
        "    else:\n",
        "        if isinstance(data.get(\"output_text\"), str):\n",
        "            text = data[\"output_text\"]\n",
        "        else:\n",
        "            texts = []\n",
        "            output = data.get(\"output\")\n",
        "            if isinstance(output, list):\n",
        "                for item in output:\n",
        "                    if isinstance(item, dict) and item.get(\"type\") == \"message\":\n",
        "                        content = item.get(\"content\")\n",
        "                        if isinstance(content, list):\n",
        "                            for block in content:\n",
        "                                if isinstance(block, dict) and block.get(\"type\") == \"output_text\" and isinstance(block.get(\"text\"), str):\n",
        "                                    texts.append(block[\"text\"])\n",
        "            text = \"\".join(texts)\n",
        "    if not text.strip():\n",
        "        fail(\"model reply text was empty\")\n",
        "    return text\n",
        "\n",
        "\n",
        "def parse_model_decision(reply):\n",
        "    stripped = reply.strip()\n",
        "    parsed = None\n",
        "    try:\n",
        "        parsed = json.loads(stripped)\n",
        "    except json.JSONDecodeError:\n",
        "        start = stripped.find(\"{\")\n",
        "        end = stripped.rfind(\"}\")\n",
        "        if start != -1 and end > start:\n",
        "            try:\n",
        "                parsed = json.loads(stripped[start:end + 1])\n",
        "            except json.JSONDecodeError as exc:\n",
        "                fail(f\"model reply JSON parse failed: {exc}\")\n",
        "    if not isinstance(parsed, dict):\n",
        "        fail(\"model reply must be a JSON object\")\n",
        "    raw_decision = parsed.get(\"decision\")\n",
        "    if not isinstance(raw_decision, str):\n",
        "        fail(\"model reply missing string 'decision'\")\n",
        "    decision = raw_decision.strip().upper()\n",
        "    if decision not in (\"CONTINUE\", \"RESET\"):\n",
        "        fail(f\"invalid model decision {raw_decision!r}; expected CONTINUE or RESET\")\n",
        "    raw_diag = parsed.get(\"diagnosis\", \"\")\n",
        "    diagnosis = raw_diag.strip() if isinstance(raw_diag, str) else \"\"\n",
        "    return decision, diagnosis\n",
        "\n",
        "\n",
        "def load_state(state_path):\n",
        "    if not state_path.is_file():\n",
        "        return {}\n",
        "    try:\n",
        "        data = json.loads(state_path.read_text(encoding=\"utf-8\"))\n",
        "    except Exception:\n",
        "        return {}\n",
        "    return data if isinstance(data, dict) else {}\n",
        "\n",
        "\n",
        "def save_state(state_path, data):\n",
        "    tmp = state_path.with_suffix(\".tmp\")\n",
        "    tmp.write_text(json.dumps(data) + \"\\n\", encoding=\"utf-8\")\n",
        "    tmp.replace(state_path)\n",
        "\n",
        "\n",
        "def is_int(value):\n",
        "    return isinstance(value, int) and not isinstance(value, bool)\n",
        "\n",
        "\n",
        "def main():\n",
        "    payload = json.loads(sys.stdin.read() or \"{}\")\n",
        "    if not isinstance(payload, dict) or payload.get(\"scope\") != \"slot\":\n",
        "        print(json.dumps({\"actions\": []}))\n",
        "        return\n",
        "    agent = int(payload[\"agent\"])\n",
        "    leg = int(payload[\"leg\"])\n",
        "    tool_calls = int(payload.get(\"tool_calls\", 0))\n",
        "    state_dir = pathlib.Path(os.environ.get(\"SMENOS_REFEREE_STATE\", \".\"))\n",
        "    state_path = state_dir / \"state.json\"\n",
        "    state = load_state(state_path)\n",
        "    same_leg = state.get(\"leg\") == leg\n",
        "    raw_seen = state.get(\"seen_valid_ids\", []) if same_leg else []\n",
        "    prev_seen_ids = [int(x) for x in raw_seen if is_int(x)] if isinstance(raw_seen, list) else []\n",
        "    visible = payload.get(\"visible_results\", [])\n",
        "    own_visible_valid_ids = [\n",
        "        int(r[\"number\"])\n",
        "        for r in visible\n",
        "        if isinstance(r, dict)\n",
        "        and r.get(\"agent\") == agent\n",
        "        and r.get(\"leg\") == leg\n",
        "        and r.get(\"verdict\") == \"valid\"\n",
        "        and is_int(r.get(\"number\"))\n",
        "    ] if isinstance(visible, list) else []\n",
        "    seen_valid_ids = sorted(set(prev_seen_ids) | set(own_visible_valid_ids))\n",
        "    if is_int(payload.get(\"leg_valid_submissions\")):\n",
        "        leg_valid = int(payload[\"leg_valid_submissions\"])\n",
        "    else:\n",
        "        leg_valid = len(seen_valid_ids)\n",
        "    has_warn_counter = is_int(payload.get(\"referee_warn_count\"))\n",
        "    warn_count = int(payload[\"referee_warn_count\"]) if has_warn_counter else 0\n",
        "    prev_valid = int(state.get(\"leg_valid_submissions\", 0)) if same_leg and is_int(state.get(\"leg_valid_submissions\")) else 0\n",
        "    if not same_leg or leg_valid > prev_valid:\n",
        "        save_state(\n",
        "            state_path,\n",
        "            {\n",
        "                \"leg\": leg,\n",
        "                \"leg_valid_submissions\": leg_valid,\n",
        "                \"seen_valid_ids\": seen_valid_ids,\n",
        "                \"warn_baseline\": warn_count,\n",
        "                \"strikes\": 0,\n",
        "            },\n",
        "        )\n",
        "        print(json.dumps({\"actions\": []}))\n",
        "        return\n",
        "    raw_baseline = state.get(\"warn_baseline\")\n",
        "    warn_baseline = min(int(raw_baseline), warn_count) if is_int(raw_baseline) else warn_count\n",
        "    prev_strikes = int(state.get(\"strikes\", 0)) if is_int(state.get(\"strikes\")) else 0\n",
        "    sock_path = os.environ.get(\"SMENOS_PROXY_SOCKET\")\n",
        "    if sock_path:\n",
        "        prompt = (\n",
        "            \"Decide whether this agent leg is stuck in a plateau. \"\n",
        "            \"Reply ONLY JSON {\\\"decision\\\": \\\"CONTINUE\\\" or \\\"RESET\\\", \\\"diagnosis\\\": \\\"...\\\"}.\\n\"\n",
        "            + json.dumps(\n",
        "                {\n",
        "                    \"leg\": leg,\n",
        "                    \"tool_calls\": tool_calls,\n",
        "                    \"leg_valid_submissions\": leg_valid,\n",
        "                    \"leg_budget_fraction\": payload.get(\"leg_budget_fraction\"),\n",
        "                    \"context_fraction\": payload.get(\"context_fraction\"),\n",
        "                    \"recent_trace\": payload.get(\"recent_trace\", [])[-12:],\n",
        "                    \"work_total_files\": payload.get(\"work_total_files\", 0),\n",
        "                }\n",
        "            )\n",
        "        )\n",
        "        reply = query_model(sock_path, prompt)\n",
        "        decision, diagnosis = parse_model_decision(reply)\n",
        "    elif tool_calls >= 50 and leg_valid == prev_valid:\n",
        "        decision = \"RESET\"\n",
        "        diagnosis = \"no new valid submissions across recent checks\"\n",
        "    else:\n",
        "        decision = \"CONTINUE\"\n",
        "        diagnosis = \"\"\n",
        "    if decision != \"RESET\":\n",
        "        save_state(\n",
        "            state_path,\n",
        "            {\n",
        "                \"leg\": leg,\n",
        "                \"leg_valid_submissions\": leg_valid,\n",
        "                \"seen_valid_ids\": seen_valid_ids,\n",
        "                \"warn_baseline\": warn_count,\n",
        "                \"strikes\": 0,\n",
        "            },\n",
        "        )\n",
        "        print(json.dumps({\"actions\": []}))\n",
        "        return\n",
        "    should_reset = (warn_count > warn_baseline) if has_warn_counter else (prev_strikes + 1 >= 2)\n",
        "    reason = diagnosis or \"no new progress on current leg\"\n",
        "    if should_reset:\n",
        "        save_state(\n",
        "            state_path,\n",
        "            {\n",
        "                \"leg\": leg,\n",
        "                \"leg_valid_submissions\": leg_valid,\n",
        "                \"seen_valid_ids\": seen_valid_ids,\n",
        "                \"warn_baseline\": warn_count,\n",
        "                \"strikes\": prev_strikes + 1,\n",
        "            },\n",
        "        )\n",
        "        print(json.dumps({\"actions\": [{\"kind\": \"reset_leg\", \"agent\": agent, \"reason\": reason}]}))\n",
        "    else:\n",
        "        save_state(\n",
        "            state_path,\n",
        "            {\n",
        "                \"leg\": leg,\n",
        "                \"leg_valid_submissions\": leg_valid,\n",
        "                \"seen_valid_ids\": seen_valid_ids,\n",
        "                \"warn_baseline\": warn_baseline,\n",
        "                \"strikes\": 1,\n",
        "            },\n",
        "        )\n",
        "        print(json.dumps({\"actions\": [{\"kind\": \"warn_agent\", \"agent\": agent, \"message\": f\"Plateau warning: {reason}. Pivot to a distinct approach or stop cleanly so this leg can rotate.\"}]}))\n",
        "\n",
        "\n",
        "if __name__ == \"__main__\":\n",
        "    main()\n",
    )
}

fn judge_py_template(objective: ScaffoldObjective) -> &'static str {
    match objective {
        ScaffoldObjective::SingleDirection => {
            "import json\nimport math\nimport os\nimport pathlib\nimport sys\n\n\ndef reject(feedback):\n    print(json.dumps({\"status\": \"invalid\", \"code\": \"invalid_submission\", \"feedback\": feedback}))\n    sys.exit(0)\n\n\nraw_stdin = sys.stdin.read()\n_judge_input = json.loads(raw_stdin) if raw_stdin.strip() else {}\nsub_dir = pathlib.Path(os.environ.get(\"SMENOS_SUBMISSION\") or \".\")\npath = sub_dir / \"solution.json\"\nif not path.is_file():\n    reject(\"missing solution.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"solution.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict) or \"value\" not in payload:\n    reject(\"solution.json must be an object with a numeric 'value' field\")\n\nraw_val = payload[\"value\"]\nif isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)):\n    reject(\"'value' must be a finite number\")\ntry:\n    x = float(raw_val)\nexcept OverflowError:\n    reject(\"'value' must be a finite number\")\nif not math.isfinite(x):\n    reject(\"'value' must be a finite number\")\nif x < -1000.0 or x > 1000.0:\n    reject(\"'value' must be between -1000 and 1000\")\n\nscore = round(100.0 / (1.0 + (x - 42.5) ** 2), 6)\nprint(json.dumps({\"status\": \"valid\", \"score\": score, \"feedback\": f\"evaluated value={x} score={score}\"}))\n"
        }
        ScaffoldObjective::ParetoFrontier => {
            "import json\nimport math\nimport os\nimport pathlib\nimport sys\n\n\ndef reject(feedback):\n    print(json.dumps({\"status\": \"invalid\", \"code\": \"invalid_submission\", \"feedback\": feedback}))\n    sys.exit(0)\n\n\nraw_stdin = sys.stdin.read()\n_judge_input = json.loads(raw_stdin) if raw_stdin.strip() else {}\nsub_dir = pathlib.Path(os.environ.get(\"SMENOS_SUBMISSION\") or \".\")\npath = sub_dir / \"solution.json\"\nif not path.is_file():\n    reject(\"missing solution.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"solution.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict):\n    reject(\"solution.json must be a JSON object\")\n\nmetrics = {}\nfor key in (\"quality\", \"cost\"):\n    if key not in payload:\n        reject(f\"solution.json is missing '{key}'\")\n    val = payload[key]\n    if isinstance(val, bool) or not isinstance(val, (int, float)):\n        reject(f\"'{key}' must be a finite number\")\n    try:\n        num = float(val)\n    except OverflowError:\n        reject(f\"'{key}' must be a finite number\")\n    if not math.isfinite(num):\n        reject(f\"'{key}' must be a finite number\")\n    metrics[key] = num\n\nprint(json.dumps({\"status\": \"valid\", \"score\": metrics, \"feedback\": \"evaluated metrics\"}))\n"
        }
        ScaffoldObjective::Catalog => {
            "import json\nimport os\nimport pathlib\nimport sys\n\nALLOWED_KEYS = {\"auth/bypass\", \"finding/example\"}\n\n\ndef reject(feedback, code=\"invalid_submission\"):\n    print(json.dumps({\"status\": \"invalid\", \"code\": code, \"feedback\": feedback}))\n    sys.exit(0)\n\n\nraw_stdin = sys.stdin.read()\n_judge_input = json.loads(raw_stdin) if raw_stdin.strip() else {}\nsub_dir = pathlib.Path(os.environ.get(\"SMENOS_SUBMISSION\") or \".\")\npath = sub_dir / \"finding.json\"\nif not path.is_file():\n    reject(\"missing finding.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"finding.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict):\n    reject(\"finding.json must be a JSON object\")\n\nkey = payload.get(\"key\")\nif not isinstance(key, str) or not key.strip() or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 or (128 <= ord(ch) <= 159) for ch in key) or key == \"-\":\n    reject(\"'key' must be a non-empty string without whitespace or control characters\")\n\nif key not in ALLOWED_KEYS:\n    reject(f\"unknown key {key!r}; allowed milestone keys: {sorted(ALLOWED_KEYS)}\", code=\"out_of_envelope\")\n\nbaton_dir = pathlib.Path(os.environ.get(\"SMENOS_BATON\", \"\"))\ncat_path = baton_dir / \"catalog.json\"\nif cat_path.is_file():\n    try:\n        active = json.loads(cat_path.read_text(encoding=\"utf-8\"))\n    except Exception:\n        active = []\n    if isinstance(active, list) and any(isinstance(e, dict) and e.get(\"key\") == key for e in active):\n        reject(f\"key {key!r} is already active in catalog.json\", code=\"duplicate_key\")\n\nsummary = payload.get(\"summary\", \"verified finding\")\nif not isinstance(summary, str) or \"\\x00\" in summary:\n    reject(\"'summary' must be a string without NUL characters\")\n\nprint(json.dumps({\"status\": \"valid\", \"key\": key, \"feedback\": summary}))\n"
        }
    }
}

fn check_bwrap_scaffold_dir(path: &Path, label: &str) -> Result<(), String> {
    if is_bwrap_reserved_path(path) {
        return Err(format!(
            "{label} {} is inside /tmp, /package or a system directory, which the default \"bwrap\" sandbox reserves; choose a directory under your home or project workspace instead",
            path.display()
        ));
    }
    Ok(())
}

pub fn init_package(dir_raw: &str, arguments: &[String]) -> Result<(), String> {
    let dir = resolve_cli_path(dir_raw, "package directory")?;
    check_bwrap_scaffold_dir(&dir, "package directory")?;
    let mut objective: Option<ScaffoldObjective> = None;
    let mut referee: Option<ScaffoldReferee> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{INIT_PACKAGE_USAGE}`"
            ));
        };
        match flag {
            "--objective" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if objective.is_some() {
                    return Err("--objective was given more than once".to_owned());
                }
                objective = Some(match raw {
                    "single-direction" => ScaffoldObjective::SingleDirection,
                    "pareto-frontier" => ScaffoldObjective::ParetoFrontier,
                    "catalog" => ScaffoldObjective::Catalog,
                    _ => {
                        return Err(format!(
                            "unknown --objective {raw:?}; use single-direction, pareto-frontier or catalog"
                        ));
                    }
                });
            }
            "--referee" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if referee.is_some() {
                    return Err("--referee was given more than once".to_owned());
                }
                referee = Some(match raw {
                    "relay" => ScaffoldReferee::Relay,
                    "plateau" => ScaffoldReferee::Plateau,
                    _ => {
                        return Err(format!("unknown --referee {raw:?}; use relay or plateau"));
                    }
                });
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{INIT_PACKAGE_USAGE}`"));
            }
        }
    }
    let objective = objective.unwrap_or(ScaffoldObjective::SingleDirection);
    let referee = referee.unwrap_or(ScaffoldReferee::Relay);
    let brief_path = dir.join(BRIEF_FILE_NAME);
    let manifest_path = dir.join(MANIFEST_FILE_NAME);
    let public_dir = dir.join(PUBLIC_DIRECTORY_NAME);
    let workspace_dir = dir.join(WORKSPACE_DIRECTORY_NAME);
    let judge_dir = dir.join(JUDGE_DIRECTORY_NAME);
    let judge_py_path = judge_dir.join(JUDGE_SCRIPT_FILE_NAME);
    let referee_dir = dir.join(REFEREE_DIRECTORY_NAME);
    let referee_py_path = referee_dir.join(REFEREE_SCRIPT_FILE_NAME);
    for existing in [&brief_path, &manifest_path, &judge_py_path] {
        if path_exists_nofollow(existing) {
            return Err(format!(
                "{} already exists; choose a new directory or remove existing package files",
                existing.display()
            ));
        }
    }
    if referee == ScaffoldReferee::Plateau && path_exists_nofollow(&referee_py_path) {
        return Err(format!(
            "{} already exists; choose a new directory or remove existing package files",
            referee_py_path.display()
        ));
    }
    directory_create(&public_dir)?;
    directory_create(&workspace_dir)?;
    directory_create(&judge_dir)?;
    file_write_atomic(&brief_path, brief_template(objective).as_bytes())?;
    let Ok(mut manifest_bytes) =
        serde_json::to_vec_pretty(&manifest_json_template(objective, referee))
    else {
        unreachable!("manifest template serializes to JSON");
    };
    manifest_bytes.push(b'\n');
    file_write_atomic(&manifest_path, &manifest_bytes)?;
    file_write_atomic(&judge_py_path, judge_py_template(objective).as_bytes())?;
    if referee == ScaffoldReferee::Plateau {
        directory_create(&referee_dir)?;
        file_write_atomic(&referee_py_path, plateau_referee_py_template().as_bytes())?;
    }
    let _ = Package::read(&dir)?;
    println!("smenos: initialized package in {}", dir.display());
    Ok(())
}

fn default_model_and_prices(provider: Provider) -> (&'static str, Prices) {
    match provider {
        Provider::Anthropic => (
            "claude-opus-4-6",
            Prices {
                input: 5.0,
                cached_input: 0.5,
                cache_write: None,
                output: 25.0,
            },
        ),
        Provider::OpenAiResponses => (
            "gpt-5",
            Prices {
                input: 1.25,
                cached_input: 0.125,
                cache_write: None,
                output: 10.0,
            },
        ),
        Provider::OpenRouter => (
            "openai/gpt-5",
            Prices {
                input: 1.25,
                cached_input: 0.125,
                cache_write: None,
                output: 10.0,
            },
        ),
    }
}

pub fn init_run(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    let run = resolve_cli_path(run_raw, "run directory")?;
    check_bwrap_scaffold_dir(&run, "run directory")?;
    let mut package_raw: Option<String> = None;
    let mut provider: Option<Provider> = None;
    let mut model: Option<String> = None;
    let mut account: Option<String> = None;
    let mut agents: Option<u32> = None;
    let mut minutes: Option<f64> = None;
    let mut budget_dollars: Option<f64> = None;
    let mut prices: Option<Prices> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{INIT_RUN_USAGE}`"
            ));
        };
        match flag {
            "--package" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if package_raw.is_some() {
                    return Err("--package was given more than once".to_owned());
                }
                package_raw = Some(raw.to_owned());
            }
            "--provider" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if provider.is_some() {
                    return Err("--provider was given more than once".to_owned());
                }
                provider = Some(parse_provider_flag(raw)?);
            }
            "--model" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if model.is_some() {
                    return Err("--model was given more than once".to_owned());
                }
                if raw.trim().is_empty() {
                    return Err("--model is blank; give a non-empty model name".to_owned());
                }
                model = Some(raw.to_owned());
            }
            "--account" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--agents" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if agents.is_some() {
                    return Err("--agents was given more than once".to_owned());
                }
                let parsed = parse_positive_usize("--agents", raw)?;
                agents =
                    Some(u32::try_from(parsed.get()).map_err(|_| {
                        format!("--agents is {raw:?}; give an integer of at least 1")
                    })?);
            }
            "--minutes" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if minutes.is_some() {
                    return Err("--minutes was given more than once".to_owned());
                }
                let parsed = parse_positive_f64("--minutes", raw)?;
                if Duration::try_from_secs_f64(parsed * SECONDS_PER_MINUTE)
                    .ok()
                    .filter(|dur| duration_fits_instant(*dur))
                    .is_none()
                {
                    return Err(format!(
                        "--minutes is {parsed}, which is too long to time; give fewer"
                    ));
                }
                minutes = Some(parsed);
            }
            "--budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if budget_dollars.is_some() {
                    return Err("--budget-dollars was given more than once".to_owned());
                }
                budget_dollars = Some(parse_positive_f64("--budget-dollars", raw)?);
            }
            "--prices" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if prices.is_some() {
                    return Err("--prices was given more than once".to_owned());
                }
                prices = Some(parse_prices_flag(raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{INIT_RUN_USAGE}`"));
            }
        }
    }

    if model.is_some() && prices.is_none() {
        return Err(
            "--model requires --prices <input,cached_input,output> (dollars per million tokens, or 0,0,0 for subscription accounts) so custom models do not inherit unrelated default prices"
                .to_owned(),
        );
    }

    let Some(package_raw) = package_raw.as_deref() else {
        return Err(format!(
            "--package <dir> is required; use `{INIT_RUN_USAGE}`"
        ));
    };
    let config_path = run.join(CONFIG_FILE_NAME);
    if path_exists_nofollow(&config_path) {
        return Err(format!(
            "{} already exists; edit it directly or choose a new run directory",
            config_path.display()
        ));
    }

    let package_resolved = resolve_cli_path(package_raw, "--package")?;
    if !is_real_dir_nofollow(&package_resolved)? {
        return Err(format!(
            "cannot use package directory {}: directory does not exist",
            package_resolved.display()
        ));
    }
    if !path_exists_nofollow(&package_resolved.join(MANIFEST_FILE_NAME)) {
        return Err(format!(
            "package {} is missing {}; create it or run `smenos init-package {}`",
            package_resolved.display(),
            MANIFEST_FILE_NAME,
            package_resolved.display()
        ));
    }
    if !path_exists_nofollow(&package_resolved.join(BRIEF_FILE_NAME)) {
        return Err(format!(
            "package {} is missing {}; create it or run `smenos init-package {}`",
            package_resolved.display(),
            BRIEF_FILE_NAME,
            package_resolved.display()
        ));
    }
    let package = Package::read(&package_resolved)?;
    let run_resolved = resolve_via_existing_ancestor(&run);
    if paths_overlap(&run_resolved, &package.directory) {
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory",
            run.display(),
            package.directory.display()
        ));
    }

    let provider = provider.unwrap_or_default();
    let (default_model, default_prices) = default_model_and_prices(provider);
    let model = model.unwrap_or_else(|| default_model.to_owned());
    let prices = prices.unwrap_or(default_prices);
    let agents = agents.unwrap_or(DEFAULT_INIT_AGENTS);
    let minutes = minutes.unwrap_or(DEFAULT_INIT_MINUTES);
    let budget_dollars = budget_dollars.unwrap_or(DEFAULT_INIT_BUDGET_DOLLARS);

    let package_config_value =
        if !Path::new(package_raw).is_absolute() && !package_raw.starts_with('~') {
            relative_path_between(&run_resolved, &package.directory)
                .unwrap_or_else(|| package.directory.clone())
        } else {
            package.directory.clone()
        };

    let mut obj = Map::new();
    obj.insert(
        "package".to_owned(),
        Value::String(package_config_value.display().to_string()),
    );
    obj.insert(
        "provider".to_owned(),
        Value::String(provider.as_str().to_owned()),
    );
    obj.insert("model".to_owned(), Value::String(model));
    if let Some(account) = account {
        obj.insert("account".to_owned(), Value::String(account));
    }
    obj.insert("agents".to_owned(), json!(agents));
    obj.insert("minutes".to_owned(), json!(minutes));
    obj.insert("budget_dollars".to_owned(), json!(budget_dollars));
    obj.insert("prices".to_owned(), json!(prices));

    let config_val = Value::Object(obj);
    let prechecked = Config::parse_value_for_run(config_val.clone(), &run_resolved)?;
    let warnings = prechecked.validate_against_package(&package)?;

    directory_create(&run)?;
    let Ok(mut bytes) = serde_json::to_vec_pretty(&config_val) else {
        unreachable!("run config object serializes to JSON");
    };
    bytes.push(b'\n');
    file_write_atomic(&config_path, &bytes)?;
    for warning in warnings {
        eprintln!("smenos: warning: {warning}");
    }
    println!("smenos: initialized run in {}", run.display());
    Ok(())
}

fn direction_str(direction: Direction) -> &'static str {
    match direction {
        Direction::Higher => "higher",
        Direction::Lower => "lower",
    }
}

fn sandbox_str(sandbox: SandboxMode) -> &'static str {
    match sandbox {
        SandboxMode::Bwrap => "bwrap",
        SandboxMode::None => "none",
    }
}

fn format_objective_summary(objective: &Objective) -> String {
    match objective {
        Objective::SingleDirection {
            direction,
            min_delta,
        } => match min_delta {
            Some(delta) => format!(
                "single-direction ({}, min_delta={delta})",
                direction_str(*direction)
            ),
            None => format!("single-direction ({})", direction_str(*direction)),
        },
        Objective::ParetoFrontier {
            metrics,
            max_entries,
        } => {
            let axes: Vec<String> = metrics
                .iter()
                .map(|(name, spec)| format!("{name}:{}", direction_str(spec.direction)))
                .collect();
            match max_entries {
                Some(cap) => format!("pareto-frontier ({}, max_entries={cap})", axes.join(", ")),
                None => format!("pareto-frontier ({})", axes.join(", ")),
            }
        }
        Objective::Catalog { rank } => match rank {
            Some(spec) => match spec.min_delta {
                Some(delta) => format!(
                    "catalog (rank={}, min_delta={delta})",
                    direction_str(spec.direction)
                ),
                None => format!("catalog (rank={})", direction_str(spec.direction)),
            },
            None => "catalog".to_owned(),
        },
    }
}

fn format_referee_summary(referee: &RefereeSpec) -> String {
    match referee {
        RefereeSpec::Relay => "relay".to_owned(),
        RefereeSpec::Command {
            command,
            scope,
            every_seconds,
            check_every_turns,
            sandbox,
            time_limit_seconds,
            memory_bytes,
        } => {
            let mut cadence = Vec::new();
            if let Some(secs) = every_seconds {
                cadence.push(format!("every={secs}s"));
            }
            if let Some(turns) = check_every_turns {
                cadence.push(format!("turns={turns}"));
            }
            format!(
                "command ({command:?}, scope={}, {}, sandbox={}, timeout={time_limit_seconds}s, memory={memory_bytes}B)",
                scope.as_str(),
                cadence.join(","),
                sandbox_str(*sandbox)
            )
        }
    }
}

fn model_spec_summary_json(spec: &ModelSpec) -> Value {
    json!({
        "provider": spec.provider.as_str(),
        "model": spec.model,
        "account": spec.account,
        "reasoning_effort": spec.reasoning_effort,
        "api_base": spec.api_base,
        "max_output_tokens": spec.max_output_tokens,
        "timeout_seconds": spec.timeout_seconds,
    })
}

fn format_requires_summary(req: &Requires) -> String {
    format!(
        "requires: cpus={} memory_bytes={} context_tokens={}",
        req.cpus.map_or_else(|| "any".to_owned(), |v| v.to_string()),
        req.memory_bytes
            .map_or_else(|| "any".to_owned(), |v| v.to_string()),
        req.context_tokens
            .map_or_else(|| "any".to_owned(), |v| v.to_string()),
    )
}

const SECRET_SCAN_FILE_BYTES_MAX: u64 = 16 * 1024 * 1024;
const REFUSAL_TRIGGER_ROLE_NAMES: &[&str] = &["breaker", "attacker", "exploiter", "hacker"];

fn extract_package_rel_paths(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for prefix in ["$PACKAGE/", "${PACKAGE}/"] {
        let mut rest = command;
        while let Some(pos) = rest.find(prefix) {
            let after = &rest[pos + prefix.len()..];
            let end = after
                .find(|ch: char| {
                    ch.is_whitespace() || matches!(ch, '"' | '\'' | ';' | '&' | '|' | ')' | '`')
                })
                .unwrap_or(after.len());
            let rel = &after[..end];
            if !rel.is_empty() && !rel.contains('$') && !out.iter().any(|item| item == rel) {
                out.push(rel.to_owned());
            }
            rest = &after[end..];
        }
    }
    out
}

fn collect_tree_digests(
    base_dir: &Path,
    dir: &Path,
    digests: &mut Vec<(String, [u8; 32])>,
) -> Result<(), String> {
    if !path_exists_nofollow(dir) || !is_real_dir_nofollow(dir)? {
        return Ok(());
    }
    for child in sorted_dir_children_safe(dir)? {
        if is_regular_file(&child) {
            if let Some(bytes) = read_regular_nofollow_optional(&child, SECRET_SCAN_FILE_BYTES_MAX)?
                && !bytes.is_empty()
            {
                let rel = child
                    .strip_prefix(base_dir)
                    .unwrap_or(&child)
                    .display()
                    .to_string();
                digests.push((rel, agent::sha256(&bytes)));
            }
        } else if is_real_dir_nofollow(&child)? {
            collect_tree_digests(base_dir, &child, digests)?;
        }
    }
    Ok(())
}

fn collect_package_warnings(package: &Package) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    for (role_name, _) in &package.manifest.roles {
        let lower = role_name.to_ascii_lowercase();
        if REFUSAL_TRIGGER_ROLE_NAMES
            .iter()
            .any(|bad| lower == *bad || lower.contains(bad))
        {
            warnings.push(format!(
                "role {role_name:?} in manifest.json uses an offensive label that can trigger upstream model safety refusals; prefer neutral role names such as \"prover\" or \"auditor\""
            ));
        }
    }
    for rel in extract_package_rel_paths(&package.manifest.judge.command) {
        let candidate = package.directory.join(&rel);
        if !path_exists_nofollow(&candidate) {
            warnings.push(format!(
                "judge.command references $PACKAGE/{rel}, which does not exist at {}",
                candidate.display()
            ));
        }
    }
    if let RefereeSpec::Command { command, .. } = &package.manifest.referee {
        for rel in extract_package_rel_paths(command) {
            let candidate = package.directory.join(&rel);
            if !path_exists_nofollow(&candidate) {
                warnings.push(format!(
                    "referee.command references $PACKAGE/{rel}, which does not exist at {}",
                    candidate.display()
                ));
            }
        }
    }
    let mut private_digests = Vec::new();
    collect_tree_digests(
        &package.directory,
        &package.directory.join(JUDGE_DIRECTORY_NAME),
        &mut private_digests,
    )?;
    collect_tree_digests(
        &package.directory,
        &package.directory.join(REFEREE_DIRECTORY_NAME),
        &mut private_digests,
    )?;
    if !private_digests.is_empty() {
        let mut exposed_digests = Vec::new();
        collect_tree_digests(
            &package.directory,
            &package.directory.join(PUBLIC_DIRECTORY_NAME),
            &mut exposed_digests,
        )?;
        collect_tree_digests(
            &package.directory,
            &package.directory.join(WORKSPACE_DIRECTORY_NAME),
            &mut exposed_digests,
        )?;
        for (exp_rel, exp_hash) in &exposed_digests {
            if let Some((priv_rel, _)) = private_digests.iter().find(|(_, h)| h == exp_hash) {
                warnings.push(format!(
                    "{exp_rel} has identical contents to protected file {priv_rel}, exposing private judge or referee data to workers"
                ));
            }
        }
    }
    Ok(warnings)
}

fn check_package_dir(dir: &Path, json_output: bool) -> Result<(), String> {
    let package = Package::read(dir)?;
    if package.manifest.judge.needs_bwrap() {
        let _judge_binds = package_binds_for_judge(&package.directory)?;
    }
    if package.manifest.referee.needs_bwrap() {
        let _referee_binds = package_binds_for_referee(&package.directory)?;
    }
    let warnings = collect_package_warnings(&package)?;
    if json_output {
        let roles: Vec<Value> = package
            .manifest
            .roles
            .iter()
            .map(|(role, baton)| {
                json!({
                    "role": role,
                    "baton": baton.as_str(),
                    "has_role_brief": package.role_briefs.contains_key(role),
                })
            })
            .collect();
        let report = json!({
            "kind": "package",
            "status": "ok",
            "directory": package.directory.display().to_string(),
            "roles": roles,
            "objective": package.manifest.objective,
            "judge": package.manifest.judge,
            "referee": package.manifest.referee,
            "requires": package.manifest.requires,
            "public": package.public_dir.is_some(),
            "workspace": package.workspace_dir.is_some(),
            "baseline": package.baseline,
            "warnings": warnings,
        });
        let Ok(rendered) = serde_json::to_string_pretty(&report) else {
            unreachable!("package check report serializes to JSON");
        };
        println!("{rendered}");
    } else {
        let roles: Vec<String> = package
            .manifest
            .roles
            .iter()
            .map(|(role, baton)| {
                if package.role_briefs.contains_key(role) {
                    format!("{role} ({}, roles/{role}.md)", baton.as_str())
                } else {
                    format!("{role} ({})", baton.as_str())
                }
            })
            .collect();
        let judge: &Judge = &package.manifest.judge;
        println!("package: {} (ok)", package.directory.display());
        println!(
            "objective: {}",
            format_objective_summary(&package.manifest.objective)
        );
        println!("roles: {}", roles.join(", "));
        println!(
            "judge: sandbox={} concurrency={} timeout={}s memory={}B command={:?}",
            sandbox_str(judge.sandbox),
            judge.concurrency,
            judge.time_limit_seconds,
            judge.memory_bytes,
            judge.command
        );
        println!(
            "referee: {}",
            format_referee_summary(&package.manifest.referee)
        );
        println!(
            "layout: public={} workspace={} baseline={}",
            if package.public_dir.is_some() {
                "yes"
            } else {
                "no"
            },
            if package.workspace_dir.is_some() {
                "yes"
            } else {
                "no"
            },
            match &package.baseline {
                Some(files) => format!("{} file(s)", files.len()),
                None => "none".to_owned(),
            }
        );
        if let Some(req) = &package.manifest.requires {
            println!("{}", format_requires_summary(req));
        }
        for warning in &warnings {
            println!("warning: {warning}");
        }
    }
    Ok(())
}

fn check_run_dir(dir: &Path, json_output: bool) -> Result<(), String> {
    let config = Config::read(dir)?;
    let _briefs = config.briefs_read()?;
    let package = Package::read_for_run(&config.package, config.package_raw(), dir)?;
    let canonical_run = dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve run directory {}: {error}", dir.display()))?;
    if paths_overlap(&canonical_run, &package.directory) {
        let hint = relative_package_hint(config.package_raw(), dir);
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory{hint}",
            dir.display(),
            package.directory.display()
        ));
    }
    let mut warnings = collect_package_warnings(&package)?;
    warnings.extend(config.validate_against_package(&package)?);
    if config.judge_model.is_some()
        && (package.manifest.judge.time_limit_seconds < 120
            || package.manifest.judge.memory_bytes < 1_073_741_824)
    {
        warnings.push(format!(
            "judge_model is configured while manifest.json judge has tight limits (time_limit_seconds={}, memory_bytes={}); raise time_limit_seconds (>= 120) and memory_bytes (>= 1073741824) to avoid LLM judge timeouts or OOM kills",
            package.manifest.judge.time_limit_seconds,
            package.manifest.judge.memory_bytes
        ));
    }
    let effective_referee = config.effective_referee(&package);
    let needs_any_bwrap = config.sandbox == SandboxMode::Bwrap
        || package.manifest.judge.needs_bwrap()
        || effective_referee.needs_bwrap();
    if needs_any_bwrap {
        if dir.starts_with(PACKAGE_INSIDE) || canonical_run.starts_with(PACKAGE_INSIDE) {
            return Err(format!(
                "{} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move the run directory outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
                dir.display()
            ));
        }
        if is_bwrap_reserved_path(dir) || is_bwrap_reserved_path(&canonical_run) {
            return Err(format!(
                "{} is inside /tmp or a system directory, which bwrap mounts itself; move the run directory, or set sandbox to \"none\"",
                dir.display()
            ));
        }
    }
    if package.manifest.judge.needs_bwrap() {
        let _ = package_binds_for_judge(&package.directory)?;
    }
    if effective_referee.needs_bwrap() {
        let _ = package_binds_for_referee(&package.directory)?;
    }
    if needs_any_bwrap {
        match Bwrap::probe() {
            Ok(bwrap) => {
                if bwrap.overlaps_system(&package.directory) {
                    return Err(format!(
                        "package {} overlaps a system directory that bwrap mounts read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
                        package.directory.display()
                    ));
                }
            }
            Err(error) => {
                warnings.push(format!("bwrap sandbox is not ready: {error}"));
            }
        }
    }
    let probe_mem = Some(
        config
            .agent_memory_bytes
            .unwrap_or(package.manifest.judge.memory_bytes),
    );
    let probe_key = match (
        config.agent_memory_bytes.is_some(),
        config.agent_cpus.is_some(),
    ) {
        (true, true) => "agent_memory_bytes and agent_cpus",
        (true, false) => "agent_memory_bytes",
        (false, true) => "agent_cpus",
        (false, false) => "memory_bytes",
    };
    let probe_policy = if config.agent_memory_bytes.is_some() || config.agent_cpus.is_some() {
        OomPolicy::Continue
    } else {
        OomPolicy::Kill
    };
    if let Err(error) =
        ResourceLimit::probe_resources(probe_mem, config.agent_cpus, probe_key, probe_policy)
    {
        warnings.push(format!("systemd resource limits are not ready: {error}"));
    }
    let mut checked_accounts = BTreeSet::new();
    let slot_accounts = config.groups.iter().map(|group| {
        (
            group.slot.account.as_str(),
            group.slot.provider,
            group.slot.auth_file.as_path(),
        )
    });
    let model_accounts = config
        .judge_model
        .iter()
        .chain(&config.referee_model)
        .map(|spec| {
            (
                spec.account.as_str(),
                spec.provider,
                spec.auth_file.as_path(),
            )
        });
    for (account, provider, auth_file) in slot_accounts.chain(model_accounts) {
        if checked_accounts.insert((account, provider.as_str()))
            && let Err(error) = validate_and_canonicalize_account_auth(auth_file, account, provider)
        {
            warnings.push(error);
        }
    }
    let render_count = config.agents.min(MAX_CHECK_RENDERED_SLOTS);
    if json_output {
        let mut slots_json = Vec::with_capacity(render_count as usize);
        for agent in 1..=render_count {
            let slot = config.slot(agent);
            let (role, baton, leg_dollars) =
                config.resolved_slot_role_and_baton(&package, agent)?;
            slots_json.push(json!({
                "agent": agent,
                "name": slot.name,
                "role": role,
                "baton": baton.as_str(),
                "provider": slot.provider.as_str(),
                "model": slot.model,
                "account": slot.account,
                "reasoning_effort": slot.reasoning_effort,
                "context_window_tokens": slot.context_window_tokens,
                "leg_dollars": leg_dollars,
            }));
        }
        let report = json!({
            "kind": "run",
            "status": "ok",
            "run": dir.display().to_string(),
            "package": package.directory.display().to_string(),
            "objective": package.manifest.objective,
            "agents": config.agents,
            "minutes": config.minutes,
            "budget_dollars": config.budget_dollars,
            "judge_model": config.judge_model.as_ref().map(model_spec_summary_json),
            "judge_budget_dollars": config.judge_budget_dollars,
            "referee": effective_referee,
            "referee_model": config.referee_model.as_ref().map(model_spec_summary_json),
            "leg_dollars": config.leg_dollars,
            "stall_dollars": config.stall_dollars,
            "resources": {
                "sandbox": sandbox_str(config.sandbox),
                "agent_cpus": config.agent_cpus,
                "agent_memory_bytes": config.agent_memory_bytes,
                "package_requires": package.manifest.requires,
            },
            "slots": slots_json,
            "slots_truncated": config.agents > render_count,
            "warnings": warnings,
        });
        let Ok(rendered) = serde_json::to_string_pretty(&report) else {
            unreachable!("run check report serializes to JSON");
        };
        println!("{rendered}");
    } else {
        println!("run: {} (ok)", dir.display());
        println!("package: {}", package.directory.display());
        println!(
            "objective: {}",
            format_objective_summary(&package.manifest.objective)
        );
        println!(
            "budget: ${:.2} over {} min ({} agent(s))",
            config.budget_dollars, config.minutes, config.agents
        );
        if let (Some(jmodel), Some(jbudget)) = (&config.judge_model, config.judge_budget_dollars) {
            println!(
                "judge_model: {} ({}/{}) budget=${:.2}",
                jmodel.model,
                jmodel.provider.as_str(),
                jmodel.account,
                jbudget
            );
        }
        if let Some(stall) = config.stall_dollars {
            println!("stall_dollars: ${stall:.2}");
        }
        println!("referee: {}", format_referee_summary(effective_referee));
        if let Some(rmodel) = &config.referee_model {
            println!(
                "referee_model: {} ({}/{})",
                rmodel.model,
                rmodel.provider.as_str(),
                rmodel.account
            );
        }
        println!(
            "resources: sandbox={} agent_cpus={} agent_memory_bytes={}",
            sandbox_str(config.sandbox),
            config
                .agent_cpus
                .map_or_else(|| "uncapped".to_owned(), |v| v.to_string()),
            config
                .agent_memory_bytes
                .map_or_else(|| "uncapped".to_owned(), |v| format!("{v}B")),
        );
        for agent in 1..=render_count {
            let slot = config.slot(agent);
            let (role, baton, leg_dollars) =
                config.resolved_slot_role_and_baton(&package, agent)?;
            let leg_str = leg_dollars.map_or_else(|| "none".to_owned(), |val| format!("${val:.2}"));
            println!(
                "  slot {agent}: role={role} baton={} model={} ({}/{}) leg_dollars={leg_str} ctx={}",
                baton.as_str(),
                slot.model,
                slot.provider.as_str(),
                slot.account,
                slot.context_window_tokens
            );
        }
        if config.agents > render_count {
            println!(
                "  ... ({} additional slot(s) omitted)",
                config.agents - render_count
            );
        }
        for warning in &warnings {
            println!("warning: {warning}");
        }
    }
    Ok(())
}

pub fn check_cli(target_raw: &str, arguments: &[String]) -> Result<(), String> {
    let dir = resolve_cli_path(target_raw, "package or run directory")?;
    let mut json_output = false;
    for arg in arguments {
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{CHECK_USAGE}`"));
        };
        if inline.is_some() {
            return Err(format!("{flag} does not take a value; use `{CHECK_USAGE}`"));
        }
        match flag {
            "--json" => {
                if json_output {
                    return Err("--json was given more than once".to_owned());
                }
                json_output = true;
            }
            _ => return Err(format!("unknown flag {flag:?}; use `{CHECK_USAGE}`")),
        }
    }
    if !is_real_dir_nofollow(&dir)? {
        return Err(format!(
            "{} does not exist; pass a package directory (containing {MANIFEST_FILE_NAME}) or a run directory (containing {CONFIG_FILE_NAME})",
            dir.display()
        ));
    }
    let has_manifest = path_exists_nofollow(&dir.join(MANIFEST_FILE_NAME));
    let has_config = path_exists_nofollow(&dir.join(CONFIG_FILE_NAME));
    match (has_manifest, has_config) {
        (true, true) => Err(format!(
            "{} contains both {MANIFEST_FILE_NAME} and {CONFIG_FILE_NAME}; keep package and run directories separate",
            dir.display()
        )),
        (true, false) => check_package_dir(&dir, json_output),
        (false, true) => check_run_dir(&dir, json_output),
        (false, false) => Err(format!(
            "{} contains neither {MANIFEST_FILE_NAME} nor {CONFIG_FILE_NAME}; pass a package directory or a run directory",
            dir.display()
        )),
    }
}
