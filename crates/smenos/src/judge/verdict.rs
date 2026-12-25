use super::Judgment;
use crate::config::Objective;
use crate::fs_safe::open_regular_nofollow;
use crate::results::{FailureReason, Score, Verdict};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const BACKWARD_SCAN_CHUNK_BYTES: usize = 8192;
pub(super) const JUDGE_VERDICT_LINE_BYTES_MAX: usize = 1_048_576;
pub(super) const PREFLIGHT_VERDICT_LINE_BYTES_MAX: usize = 65_536;
const VERDICT_PREVIEW_CHARS_MAX: usize = 1024;
const LINE_EXAMPLE_SINGLE: &str = r#"{"valid": true, "measure": 17, "notes": "..."}"#;
const LINE_EXAMPLE_FRONTIER: &str = r#"{"valid": true, "metrics": {"<name>": 17}, "notes": "..."}"#;
const LINE_EXAMPLE_CATALOG: &str =
    r#"{"valid": true, "dedup_key": "<key>", "tags": {"<name>": "<value>"}, "notes": "..."}"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    valid: bool,
    measure: Option<f64>,
    metrics: Option<BTreeMap<String, f64>>,
    dedup_key: Option<String>,
    tags: Option<BTreeMap<String, String>>,
    #[serde(default)]
    notes: String,
    #[serde(default = "withdraws_none")]
    withdraws: Value,
    #[serde(default, deserialize_with = "deserialize_present")]
    failure_reason: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present")]
    spend_dollars: Option<Value>,
}

fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

fn withdraws_none() -> Value {
    Value::Array(Vec::new())
}

pub(super) fn invalid(failure_reason: FailureReason, notes: String) -> Judgment {
    invalid_with_spend(failure_reason, notes, None)
}

fn invalid_with_spend(
    failure_reason: FailureReason,
    notes: String,
    spend_dollars: Option<f64>,
) -> Judgment {
    Judgment {
        verdict: Verdict::Invalid {
            failure_reason,
            notes,
        },
        withdraws: Vec::new(),
        spend_dollars,
    }
}

pub fn withdraws_wrong(why: &str, spend_dollars: Option<f64>) -> Judgment {
    invalid_with_spend(
        FailureReason::InvalidWithdrawal,
        format!(
            "the judge's `withdraws` is wrong: {why}; it lists the numbers of earlier results that are valid, each once"
        ),
        spend_dollars,
    )
}

pub fn duplicate_finding(dedup_key: &str, existing: u64, spend_dollars: Option<f64>) -> Judgment {
    invalid_with_spend(
        FailureReason::DuplicateKey,
        format!(
            "duplicate dedup_key {dedup_key:?}: already held by valid result R-{existing}; withdraw {existing} to supersede it or submit a distinct finding"
        ),
        spend_dollars,
    )
}

pub fn combine_recheck_spend(command_spend: Option<f64>, mut recheck: Judgment) -> Judgment {
    match (command_spend, recheck.spend_dollars) {
        (Some(first), Some(second)) => {
            let sum = first + second;
            if sum.is_finite() && sum >= 0.0 {
                recheck.spend_dollars = Some(if sum == 0.0 { 0.0 } else { sum });
                recheck
            } else {
                invalid_with_spend(
                    FailureReason::JudgeError,
                    format!("the combined judge spend_dollars ({first} + {second}) is not finite"),
                    Some(first),
                )
            }
        }
        (Some(first), None) => {
            recheck.spend_dollars = Some(first);
            recheck
        }
        (None, Some(_)) | (None, None) => recheck,
    }
}

fn preview_verdict_text(text: &str) -> String {
    let mut chars = text.char_indices();
    match chars.nth(VERDICT_PREVIEW_CHARS_MAX) {
        Some((byte_idx, _)) => format!("{}...", &text[..byte_idx]),
        None => text.to_owned(),
    }
}

fn validate_dedup_key(dedup_key: &str, line_preview: &str) -> Result<(), String> {
    if dedup_key.is_empty() {
        return Err(format!(
            "the judge's dedup_key is empty; give a non-empty canonical key: {line_preview}"
        ));
    }
    if dedup_key == "-" {
        return Err(format!(
            "the judge's dedup_key \"-\" is reserved; give another key: {line_preview}"
        ));
    }
    if dedup_key
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        let key_preview = preview_verdict_text(dedup_key);
        return Err(format!(
            "the judge's dedup_key {key_preview:?} contains whitespace or control characters; give a key without them: {line_preview}"
        ));
    }
    Ok(())
}

fn validate_tag_token(kind: &str, token: &str, line_preview: &str) -> Result<(), String> {
    if token.is_empty() {
        return Err(format!(
            "the judge's tags contain an empty {kind}; give non-empty tag keys and values: {line_preview}"
        ));
    }
    if token == "-" {
        return Err(format!(
            "the judge's tag {kind} \"-\" is reserved; give another {kind}: {line_preview}"
        ));
    }
    if token.chars().any(|character| {
        character.is_whitespace() || character.is_control() || character == '=' || character == ','
    }) {
        let token_preview = preview_verdict_text(token);
        return Err(format!(
            "the judge's tag {kind} {token_preview:?} contains whitespace, control characters, '=' or ','; give a {kind} without them: {line_preview}"
        ));
    }
    Ok(())
}

fn withdraws_numbers(withdraws: &Value) -> Result<Vec<u64>, String> {
    let Value::Array(items) = withdraws else {
        let shown = preview_verdict_text(&withdraws.to_string());
        return Err(format!("it is {shown}, which is not a list"));
    };
    items
        .iter()
        .map(|item| {
            item.as_u64().ok_or_else(|| {
                let shown = preview_verdict_text(&item.to_string());
                format!("{shown} is not a submission number")
            })
        })
        .collect()
}

pub(super) fn stdout_judgment(stdout: &str, objective: &Objective) -> Judgment {
    let format = match objective {
        Objective::SingleDirection { .. } => LINE_EXAMPLE_SINGLE,
        Objective::ParetoFrontier { .. } => LINE_EXAMPLE_FRONTIER,
        Objective::Catalog => LINE_EXAMPLE_CATALOG,
    };
    let Some(line) = stdout.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
        return invalid(
            FailureReason::JudgeError,
            format!("the judge printed nothing; it must end with a JSON line such as {format}"),
        );
    };
    let preview = preview_verdict_text(line);
    let verdict: Line = match serde_json::from_str(line) {
        Ok(verdict) => verdict,
        Err(error) => {
            return invalid(
                FailureReason::JudgeError,
                format!(
                    "the judge's last line is not a JSON line such as {format} ({error}): {preview}"
                ),
            );
        }
    };
    let spend_dollars = match &verdict.spend_dollars {
        None => None,
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() && value >= 0.0 => {
                Some(if value == 0.0 { 0.0 } else { value })
            }
            _ => {
                let shown = preview_verdict_text(&number.to_string());
                return invalid(
                    FailureReason::JudgeError,
                    format!(
                        "the judge's spend_dollars {shown} is not a finite non-negative number: {preview}"
                    ),
                );
            }
        },
        Some(other) => {
            let shown = preview_verdict_text(&other.to_string());
            return invalid(
                FailureReason::JudgeError,
                format!(
                    "the judge's spend_dollars {shown} is not a finite non-negative number: {preview}"
                ),
            );
        }
    };
    if verdict.notes.contains('\0') {
        return invalid_with_spend(
            FailureReason::JudgeError,
            format!("the judge's notes contain a NUL character; print plain text: {preview}"),
            spend_dollars,
        );
    }
    let failure_reason = if verdict.valid {
        if verdict.failure_reason.is_some() {
            return invalid_with_spend(
                FailureReason::JudgeError,
                format!(
                    "the judge set failure_reason on a valid verdict; omit failure_reason when valid is true: {preview}"
                ),
                spend_dollars,
            );
        }
        None
    } else {
        let reason = match &verdict.failure_reason {
            None => FailureReason::Rejected,
            Some(Value::String(raw)) => match FailureReason::from_judge_output(raw) {
                Some(reason) => reason,
                None => {
                    let raw_preview = preview_verdict_text(raw);
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "the judge's failure_reason {raw_preview:?} is not accepted; omit it or use \"rejected\", \"invalid_submission\" or \"judge_refusal\": {preview}"
                        ),
                        spend_dollars,
                    );
                }
            },
            Some(other) => {
                let shown = preview_verdict_text(&other.to_string());
                return invalid_with_spend(
                    FailureReason::JudgeError,
                    format!(
                        "the judge's failure_reason {shown} is not accepted; omit it or use \"rejected\", \"invalid_submission\" or \"judge_refusal\": {preview}"
                    ),
                    spend_dollars,
                );
            }
        };
        Some(reason)
    };
    if !verdict.valid {
        let empty = matches!(&verdict.withdraws, Value::Array(items) if items.is_empty());
        if !empty {
            return invalid_with_spend(
                FailureReason::JudgeError,
                format!(
                    "the judge set withdraws on an invalid verdict; omit withdraws or pass [] when valid is false: {preview}"
                ),
                spend_dollars,
            );
        }
    }
    let withdraws = match withdraws_numbers(&verdict.withdraws) {
        Ok(withdraws) => withdraws,
        Err(why) => return withdraws_wrong(&why, spend_dollars),
    };
    let verdict = if !verdict.valid {
        let Some(failure_reason) = failure_reason else {
            unreachable!("invalid verdict has a validated failure_reason");
        };
        let notes = if verdict.notes.trim().is_empty() {
            "the judge found it not valid and gave no notes".to_owned()
        } else {
            verdict.notes
        };
        Verdict::Invalid {
            failure_reason,
            notes,
        }
    } else {
        match objective {
            Objective::SingleDirection { .. } => {
                if verdict.metrics.is_some() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "this package uses measure, not metrics; omit metrics and print measure: {preview}"
                        ),
                        spend_dollars,
                    );
                }
                if verdict.dedup_key.is_some() || verdict.tags.is_some() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "this package uses measure, not catalog fields; omit dedup_key and tags and print measure: {preview}"
                        ),
                        spend_dollars,
                    );
                }
                match verdict.measure {
                    Some(measure) if measure.is_finite() => Verdict::Valid {
                        score: Score::Measure {
                            measure: if measure == 0.0 { 0.0 } else { measure },
                        },
                        notes: verdict.notes,
                    },
                    Some(_) | None => {
                        return invalid_with_spend(
                            FailureReason::JudgeError,
                            format!("the judge said valid without a finite measure: {preview}"),
                            spend_dollars,
                        );
                    }
                }
            }
            Objective::ParetoFrontier { metrics: spec, .. } => {
                if verdict.measure.is_some() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "this package uses metrics, not measure; omit measure and print metrics: {preview}"
                        ),
                        spend_dollars,
                    );
                }
                if verdict.dedup_key.is_some() || verdict.tags.is_some() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "this package uses metrics, not catalog fields; omit dedup_key and tags and print metrics: {preview}"
                        ),
                        spend_dollars,
                    );
                }
                let Some(mut metrics) = verdict.metrics else {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!("the judge said valid without metrics: {preview}"),
                        spend_dollars,
                    );
                };
                let missing: Vec<&str> = spec
                    .keys()
                    .filter(|name| !metrics.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                let unknown: Vec<&str> = metrics
                    .keys()
                    .filter(|name| !spec.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                match (missing.is_empty(), unknown.is_empty()) {
                    (false, false) => {
                        let unk = preview_verdict_text(&unknown.join(", "));
                        return invalid_with_spend(
                            FailureReason::JudgeError,
                            format!(
                                "the judge's metrics missed {} and had unknown {unk}: {preview}",
                                missing.join(", ")
                            ),
                            spend_dollars,
                        );
                    }
                    (false, true) => {
                        return invalid_with_spend(
                            FailureReason::JudgeError,
                            format!(
                                "the judge's metrics missed {}: {preview}",
                                missing.join(", ")
                            ),
                            spend_dollars,
                        );
                    }
                    (true, false) => {
                        let unk = preview_verdict_text(&unknown.join(", "));
                        return invalid_with_spend(
                            FailureReason::JudgeError,
                            format!("the judge's metrics had unknown {unk}: {preview}"),
                            spend_dollars,
                        );
                    }
                    (true, true) => {}
                }
                let non_finite: Vec<&str> = metrics
                    .iter()
                    .filter(|(_, value)| !value.is_finite())
                    .map(|(name, _)| name.as_str())
                    .collect();
                if !non_finite.is_empty() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "the judge's metrics had non-finite {}: {preview}",
                            non_finite.join(", ")
                        ),
                        spend_dollars,
                    );
                }
                for value in metrics.values_mut() {
                    if *value == 0.0 {
                        *value = 0.0;
                    }
                }
                Verdict::Valid {
                    score: Score::Metrics { metrics },
                    notes: verdict.notes,
                }
            }
            Objective::Catalog => {
                if verdict.measure.is_some() || verdict.metrics.is_some() {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!(
                            "this package uses catalog mode, not measure or metrics; omit measure and metrics and print dedup_key: {preview}"
                        ),
                        spend_dollars,
                    );
                }
                let Some(dedup_key) = verdict.dedup_key else {
                    return invalid_with_spend(
                        FailureReason::JudgeError,
                        format!("the judge said valid without a dedup_key: {preview}"),
                        spend_dollars,
                    );
                };
                if let Err(error) = validate_dedup_key(&dedup_key, &preview) {
                    return invalid_with_spend(FailureReason::JudgeError, error, spend_dollars);
                }
                let tags = verdict.tags.unwrap_or_default();
                for (key, value) in &tags {
                    if let Err(error) = validate_tag_token("key", key, &preview) {
                        return invalid_with_spend(FailureReason::JudgeError, error, spend_dollars);
                    }
                    if let Err(error) = validate_tag_token("value", value, &preview) {
                        return invalid_with_spend(FailureReason::JudgeError, error, spend_dollars);
                    }
                }
                Verdict::Valid {
                    score: Score::Finding { dedup_key, tags },
                    notes: verdict.notes,
                }
            }
        }
    };
    Judgment {
        verdict,
        withdraws,
        spend_dollars,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LastLine {
    Empty,
    Line(String),
    TooLong,
}

fn read_last_nonempty_line_from<R: Read + Seek>(
    reader: &mut R,
    mut cursor: u64,
    display: &Path,
    max_bytes: usize,
) -> Result<LastLine, String> {
    let mut chunk = [0_u8; BACKWARD_SCAN_CHUNK_BYTES];
    while cursor > 0 {
        let mut end_offset = None;
        while cursor > 0 {
            let read_len = (cursor.min(BACKWARD_SCAN_CHUNK_BYTES as u64)) as usize;
            let start = cursor - read_len as u64;
            reader
                .seek(SeekFrom::Start(start))
                .map_err(|error| format!("cannot seek {}: {error}", display.display()))?;
            reader
                .read_exact(&mut chunk[..read_len])
                .map_err(|error| format!("cannot read {}: {error}", display.display()))?;
            if let Some(pos) = chunk[..read_len]
                .iter()
                .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'\x0b' | b'\x0c'))
            {
                end_offset = Some(start + pos as u64 + 1);
                break;
            }
            cursor = start;
        }
        let Some(end) = end_offset else {
            return Ok(LastLine::Empty);
        };
        let mut scan_cursor = end;
        let mut line_start = 0_u64;
        while scan_cursor > 0 {
            let read_len = (scan_cursor.min(BACKWARD_SCAN_CHUNK_BYTES as u64)) as usize;
            let start = scan_cursor - read_len as u64;
            reader
                .seek(SeekFrom::Start(start))
                .map_err(|error| format!("cannot seek {}: {error}", display.display()))?;
            reader
                .read_exact(&mut chunk[..read_len])
                .map_err(|error| format!("cannot read {}: {error}", display.display()))?;
            if let Some(nl_pos) = chunk[..read_len].iter().rposition(|&byte| byte == b'\n') {
                line_start = start + nl_pos as u64 + 1;
                break;
            }
            if end - start > max_bytes as u64 {
                return Ok(LastLine::TooLong);
            }
            scan_cursor = start;
        }
        if end - line_start > max_bytes as u64 {
            return Ok(LastLine::TooLong);
        }
        let line_len = (end - line_start) as usize;
        let mut buf = vec![0_u8; line_len];
        reader
            .seek(SeekFrom::Start(line_start))
            .map_err(|error| format!("cannot seek {}: {error}", display.display()))?;
        reader
            .read_exact(&mut buf)
            .map_err(|error| format!("cannot read {}: {error}", display.display()))?;
        let trimmed = String::from_utf8_lossy(&buf).trim().to_owned();
        if !trimmed.is_empty() {
            return Ok(LastLine::Line(trimmed));
        }
        cursor = line_start;
    }
    Ok(LastLine::Empty)
}

pub(super) fn read_last_nonempty_line(path: &Path, max_bytes: usize) -> Result<LastLine, String> {
    let mut file = open_regular_nofollow(path)?;
    let len = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
        .len();
    read_last_nonempty_line_from(&mut file, len, path, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn backward_last_line_reader_handles_chunk_boundaries_unicode_whitespace_and_exact_caps() {
        let dummy = Path::new("stdout.log");
        let scan = |bytes: &[u8], cap: usize| -> LastLine {
            let mut cur = Cursor::new(bytes);
            match read_last_nonempty_line_from(&mut cur, bytes.len() as u64, dummy, cap) {
                Ok(res) => res,
                Err(err) => panic!("read_last_nonempty_line_from: {err}"),
            }
        };

        assert_eq!(scan(b"", 1024), LastLine::Empty);
        assert_eq!(scan(b"  \t\r\n \n\t ", 1024), LastLine::Empty);
        assert_eq!(
            scan("{\"ok\":1}\n\u{00A0}\u{3000}\n  ".as_bytes(), 1024),
            LastLine::Line("{\"ok\":1}".to_owned())
        );
        assert_eq!(scan("\u{00A0}\u{3000}".as_bytes(), 1024), LastLine::Empty);

        for prefix_len in [0_usize, 1, 8191, 8192, 8193, 16384] {
            let mut data = vec![b'a'; prefix_len];
            data.push(b'\n');
            let exact_cap = 20_000_usize;
            let payload = "v".repeat(exact_cap);
            data.extend_from_slice(payload.as_bytes());
            data.extend_from_slice(b"   \r\n\n");
            assert_eq!(
                scan(&data, exact_cap),
                LastLine::Line(payload),
                "exact cap failed at prefix_len={prefix_len}"
            );
            assert_eq!(
                scan(&data, exact_cap - 1),
                LastLine::TooLong,
                "cap - 1 should be TooLong at prefix_len={prefix_len}"
            );
        }
    }
}
