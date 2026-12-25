use super::{Judgment, Outcome};
use crate::config::{BatonMode, Objective};
use crate::results::{FaultKind, Score};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;

pub(super) const JUDGE_VERDICT_LINE_BYTES_MAX: usize = 1_048_576;
const VERDICT_PREVIEW_CHARS_MAX: usize = 1024;
const STREAM_READ_CHUNK_BYTES: usize = 8192;
const LINE_EXAMPLE_SINGLE: &str =
    r#"{"status": "valid", "score": 17.0, "feedback": "...", "summary": "..."}"#;
const LINE_EXAMPLE_FRONTIER: &str =
    r#"{"status": "valid", "score": {"<name>": 17.0}, "feedback": "...", "summary": "..."}"#;
const LINE_EXAMPLE_CATALOG: &str =
    r#"{"status": "valid", "key": "<key>", "feedback": "...", "summary": "..."}"#;
const LINE_EXAMPLE_RANKED_CATALOG: &str =
    r#"{"status": "valid", "key": "<key>", "score": 17.0, "feedback": "...", "summary": "..."}"#;

enum RawJudgeScore {
    Scalar(f64),
    Metrics(BTreeMap<String, f64>),
}

struct RawJudgeScoreVisitor;

impl<'de> Visitor<'de> for RawJudgeScoreVisitor {
    type Value = RawJudgeScore;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a finite scalar score or a metrics object without duplicate keys")
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(RawJudgeScore::Scalar(value as f64))
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(RawJudgeScore::Scalar(value as f64))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(RawJudgeScore::Scalar(value))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
        let mut map = BTreeMap::new();
        while let Some(key) = access.next_key::<String>()? {
            if map.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate score metric key {key:?}"
                )));
            }
            let value = access.next_value::<f64>()?;
            map.insert(key, value);
        }
        Ok(RawJudgeScore::Metrics(map))
    }
}

impl<'de> Deserialize<'de> for RawJudgeScore {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RawJudgeScoreVisitor)
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
enum JudgeOutput {
    Valid {
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        score: Option<RawJudgeScore>,
        #[serde(default)]
        withdraws: Vec<u64>,
        #[serde(default)]
        feedback: Option<String>,
        #[serde(default)]
        summary: Option<String>,
    },
    Invalid {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        feedback: Option<String>,
        #[serde(default)]
        summary: Option<String>,
    },
    Retry {
        #[serde(default)]
        feedback: Option<String>,
        #[serde(default)]
        summary: Option<String>,
    },
}

pub(super) fn judge_fault(fault: FaultKind, feedback: String) -> Judgment {
    Judgment::JudgeFault {
        fault,
        feedback,
        spend_dollars: None,
    }
}

pub fn withdraws_wrong(why: &str, spend_dollars: Option<f64>) -> Judgment {
    Judgment::JudgeFault {
        fault: FaultKind::InvalidWithdrawal,
        feedback: format!(
            "the judge's `withdraws` is wrong: {why}; it lists the numbers of earlier results that are valid, each once"
        ),
        spend_dollars,
    }
}

pub fn duplicate_finding_for_mode(
    key: &str,
    existing: u64,
    baton_mode: BatonMode,
    spend_dollars: Option<f64>,
) -> Judgment {
    let feedback = if baton_mode == BatonMode::Blind {
        format!(
            "duplicate key {key:?}: key {key:?} was already accepted earlier in this run (own entry R-{existing}); submit a distinct finding"
        )
    } else {
        format!(
            "duplicate key {key:?}: key {key:?} is already active in the catalog (entry R-{existing}); submit a distinct finding or satisfy the package's upgrade criteria so the judge supersedes it"
        )
    };
    Judgment::Invalid {
        code: Some("duplicate_key".to_owned()),
        feedback,
        summary: None,
        spend_dollars,
    }
}

fn preview_verdict_text(text: &str) -> String {
    let mut chars = text.char_indices();
    match chars.nth(VERDICT_PREVIEW_CHARS_MAX) {
        Some((byte_idx, _)) => format!("{}...", &text[..byte_idx]),
        None => text.to_owned(),
    }
}

fn validate_token(label: &str, value: &str, line_preview: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!(
            "the judge's {label} is empty; give a non-empty {label}: {line_preview}"
        ));
    }
    if value == "-" {
        return Err(format!(
            "the judge's {label} \"-\" is reserved; give another {label}: {line_preview}"
        ));
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        let token_preview = preview_verdict_text(value);
        return Err(format!(
            "the judge's {label} {token_preview:?} contains whitespace or control characters; give a {label} without them: {line_preview}"
        ));
    }
    Ok(())
}

fn validate_optional_text(
    label: &str,
    value: Option<String>,
    line_preview: &str,
) -> Result<Option<String>, String> {
    let Some(text) = value else {
        return Ok(None);
    };
    if text.contains('\0') {
        return Err(format!(
            "the judge's {label} contains a NUL character; print plain text: {line_preview}"
        ));
    }
    Ok(Some(text))
}

fn canonical_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn objective_example(objective: &Objective) -> &'static str {
    match objective {
        Objective::SingleDirection { .. } => LINE_EXAMPLE_SINGLE,
        Objective::ParetoFrontier { .. } => LINE_EXAMPLE_FRONTIER,
        Objective::Catalog { rank: None } => LINE_EXAMPLE_CATALOG,
        Objective::Catalog { rank: Some(_) } => LINE_EXAMPLE_RANKED_CATALOG,
    }
}

pub(super) fn stdout_outcome(stdout: &str, objective: &Objective) -> Outcome {
    let format = objective_example(objective);
    let Some(line) = stdout.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
        return Outcome::Settled(judge_fault(
            FaultKind::InvalidOutput,
            format!("the judge printed nothing; it must end with a JSON line such as {format}"),
        ));
    };
    let preview = preview_verdict_text(line);
    let parsed: JudgeOutput = match serde_json::from_str(line) {
        Ok(output) => output,
        Err(error) => {
            return Outcome::Settled(judge_fault(
                FaultKind::InvalidOutput,
                format!(
                    "the judge's last line is not a valid JudgeOutput JSON line such as {format} ({error}): {preview}"
                ),
            ));
        }
    };
    match parsed {
        JudgeOutput::Retry { feedback, summary } => {
            let feedback = match validate_optional_text("feedback", feedback, &preview) {
                Ok(val) => val,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let summary = match validate_optional_text("summary", summary, &preview) {
                Ok(val) => val,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let message = feedback
                .filter(|text| !text.trim().is_empty())
                .or_else(|| summary.filter(|text| !text.trim().is_empty()))
                .unwrap_or_else(|| "the judge requested a retry".to_owned());
            Outcome::Retry { feedback: message }
        }
        JudgeOutput::Invalid {
            code,
            feedback,
            summary,
        } => {
            if let Some(ref code_str) = code
                && let Err(err) = validate_token("code", code_str, &preview)
            {
                return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err));
            }
            let feedback = match validate_optional_text("feedback", feedback, &preview) {
                Ok(val) => val,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let summary = match validate_optional_text("summary", summary, &preview) {
                Ok(val) => val,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let resolved_feedback = match feedback {
                Some(text) if !text.trim().is_empty() => text,
                _ => match &code {
                    Some(c) => format!("the judge rejected the submission ({c})"),
                    None => "the judge found the submission invalid".to_owned(),
                },
            };
            Outcome::Settled(Judgment::Invalid {
                code,
                feedback: resolved_feedback,
                summary,
                spend_dollars: None,
            })
        }
        JudgeOutput::Valid {
            key,
            score,
            withdraws,
            feedback,
            summary,
        } => {
            let feedback = match validate_optional_text("feedback", feedback, &preview) {
                Ok(val) => val.unwrap_or_default(),
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let summary = match validate_optional_text("summary", summary, &preview) {
                Ok(val) => val,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            let validated_score = match validate_valid_score(objective, key, score, &preview) {
                Ok(s) => s,
                Err(err) => return Outcome::Settled(judge_fault(FaultKind::InvalidOutput, err)),
            };
            Outcome::Settled(Judgment::Valid {
                score: validated_score,
                withdraws,
                feedback,
                summary,
                spend_dollars: None,
            })
        }
    }
}

fn validate_valid_score(
    objective: &Objective,
    key: Option<String>,
    score: Option<RawJudgeScore>,
    preview: &str,
) -> Result<Score, String> {
    match objective {
        Objective::SingleDirection { .. } => {
            if key.is_some() {
                return Err(format!(
                    "this package uses single-direction scalar score, not catalog key; omit key: {preview}"
                ));
            }
            match score {
                Some(RawJudgeScore::Scalar(measure)) if measure.is_finite() => Ok(Score::Measure {
                    measure: canonical_zero(measure),
                }),
                Some(RawJudgeScore::Metrics(_)) => Err(format!(
                    "this package uses a scalar score, not a metrics map: {preview}"
                )),
                Some(RawJudgeScore::Scalar(_)) | None => Err(format!(
                    "the judge said valid without a finite scalar score: {preview}"
                )),
            }
        }
        Objective::ParetoFrontier { metrics: spec, .. } => {
            if key.is_some() {
                return Err(format!(
                    "this package uses pareto-frontier metrics score, not catalog key; omit key: {preview}"
                ));
            }
            let mut metrics = match score {
                Some(RawJudgeScore::Metrics(map)) => map,
                Some(RawJudgeScore::Scalar(_)) => {
                    return Err(format!(
                        "this package uses a metrics map score, not a scalar score: {preview}"
                    ));
                }
                None => {
                    return Err(format!(
                        "the judge said valid without a metrics map score: {preview}"
                    ));
                }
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
                    return Err(format!(
                        "the judge's score metrics missed {} and had unknown {unk}: {preview}",
                        missing.join(", ")
                    ));
                }
                (false, true) => {
                    return Err(format!(
                        "the judge's score metrics missed {}: {preview}",
                        missing.join(", ")
                    ));
                }
                (true, false) => {
                    let unk = preview_verdict_text(&unknown.join(", "));
                    return Err(format!(
                        "the judge's score metrics had unknown {unk}: {preview}"
                    ));
                }
                (true, true) => {}
            }
            let non_finite: Vec<&str> = metrics
                .iter()
                .filter(|(_, value)| !value.is_finite())
                .map(|(name, _)| name.as_str())
                .collect();
            if !non_finite.is_empty() {
                return Err(format!(
                    "the judge's score metrics had non-finite {}: {preview}",
                    non_finite.join(", ")
                ));
            }
            for value in metrics.values_mut() {
                *value = canonical_zero(*value);
            }
            Ok(Score::Metrics { metrics })
        }
        Objective::Catalog { rank: None } => {
            if score.is_some() {
                return Err(format!(
                    "this package uses unranked catalog mode; omit score and print key: {preview}"
                ));
            }
            let Some(key) = key else {
                return Err(format!("the judge said valid without a key: {preview}"));
            };
            validate_token("key", &key, preview)?;
            Ok(Score::Finding { key, score: None })
        }
        Objective::Catalog { rank: Some(_) } => {
            let Some(key) = key else {
                return Err(format!("the judge said valid without a key: {preview}"));
            };
            validate_token("key", &key, preview)?;
            match score {
                Some(RawJudgeScore::Scalar(value)) if value.is_finite() => Ok(Score::Finding {
                    key,
                    score: Some(canonical_zero(value)),
                }),
                Some(RawJudgeScore::Metrics(_)) => Err(format!(
                    "this package uses ranked catalog scalar score, not a metrics map: {preview}"
                )),
                Some(RawJudgeScore::Scalar(_)) | None => Err(format!(
                    "this package uses ranked catalog mode; the judge said valid without a finite scalar score: {preview}"
                )),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LastLine {
    Empty,
    Line(String),
    TooLong,
}

fn check_overflow_bytes_for_non_ws(
    pending: &mut Vec<u8>,
    bytes: &[u8],
    has_non_ws: &mut bool,
    final_chunk: bool,
) {
    if *has_non_ws {
        return;
    }
    for &byte in bytes {
        pending.push(byte);
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                if valid.chars().any(|ch| !ch.is_whitespace()) {
                    *has_non_ws = true;
                    pending.clear();
                    return;
                }
                pending.clear();
            }
            Err(err) => {
                if err.error_len().is_some() || pending.len() >= 4 {
                    *has_non_ws = true;
                    pending.clear();
                    return;
                }
            }
        }
    }
    if final_chunk && !pending.is_empty() {
        *has_non_ws = true;
        pending.clear();
    }
}

pub(super) fn read_last_nonempty_line_stream<R: Read>(
    mut reader: R,
    max_bytes: usize,
) -> Result<LastLine, String> {
    let mut last_nonempty = LastLine::Empty;
    let mut cur_buf: Vec<u8> = Vec::new();
    let mut cur_overflowed = false;
    let mut cur_has_non_ws = false;
    let mut utf8_rem: Vec<u8> = Vec::with_capacity(4);
    let mut chunk = [0_u8; STREAM_READ_CHUNK_BYTES];

    let finish_line = |cur_buf: &mut Vec<u8>,
                       cur_overflowed: &mut bool,
                       cur_has_non_ws: &mut bool,
                       utf8_rem: &mut Vec<u8>,
                       last_nonempty: &mut LastLine| {
        if *cur_overflowed {
            check_overflow_bytes_for_non_ws(utf8_rem, &[], cur_has_non_ws, true);
            if *cur_has_non_ws {
                *last_nonempty = LastLine::TooLong;
            }
        } else if !cur_buf.is_empty() {
            let trimmed = String::from_utf8_lossy(cur_buf).trim().to_owned();
            if !trimmed.is_empty() {
                *last_nonempty = LastLine::Line(trimmed);
            }
        }
        cur_buf.clear();
        *cur_overflowed = false;
        *cur_has_non_ws = false;
        utf8_rem.clear();
    };

    loop {
        let count = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("cannot read judge stdout: {err}")),
        };
        let mut slice = &chunk[..count];
        while !slice.is_empty() {
            let (part, saw_nl) = match slice.iter().position(|&b| b == b'\n') {
                Some(pos) => (&slice[..pos], true),
                None => (slice, false),
            };
            if !cur_overflowed {
                let trimmed_len = if saw_nl {
                    let end = part
                        .iter()
                        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\x0b' | b'\x0c'))
                        .map_or(0, |idx| idx + 1);
                    if end == 0 && !cur_buf.is_empty() {
                        let buf_end = cur_buf
                            .iter()
                            .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\x0b' | b'\x0c'))
                            .map_or(0, |idx| idx + 1);
                        cur_buf.truncate(buf_end);
                    }
                    end
                } else {
                    part.len()
                };
                let effective = &part[..trimmed_len];
                if cur_buf.len().saturating_add(effective.len()) <= max_bytes {
                    cur_buf.extend_from_slice(effective);
                } else {
                    cur_overflowed = true;
                    let existing = std::mem::take(&mut cur_buf);
                    check_overflow_bytes_for_non_ws(
                        &mut utf8_rem,
                        &existing,
                        &mut cur_has_non_ws,
                        false,
                    );
                    check_overflow_bytes_for_non_ws(
                        &mut utf8_rem,
                        part,
                        &mut cur_has_non_ws,
                        saw_nl,
                    );
                }
            } else {
                check_overflow_bytes_for_non_ws(&mut utf8_rem, part, &mut cur_has_non_ws, saw_nl);
            }
            if saw_nl {
                finish_line(
                    &mut cur_buf,
                    &mut cur_overflowed,
                    &mut cur_has_non_ws,
                    &mut utf8_rem,
                    &mut last_nonempty,
                );
                slice = &slice[part.len() + 1..];
            } else {
                break;
            }
        }
    }
    finish_line(
        &mut cur_buf,
        &mut cur_overflowed,
        &mut cur_has_non_ws,
        &mut utf8_rem,
        &mut last_nonempty,
    );
    Ok(last_nonempty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Direction, MetricSpec};
    use std::io::Cursor;

    #[test]
    fn stream_last_line_reader_handles_chunk_boundaries_unicode_whitespace_and_exact_caps() {
        let scan = |bytes: &[u8], cap: usize| -> LastLine {
            match read_last_nonempty_line_stream(Cursor::new(bytes), cap) {
                Ok(res) => res,
                Err(err) => panic!("read_last_nonempty_line_stream: {err}"),
            }
        };

        assert_eq!(scan(b"", 1024), LastLine::Empty);
        assert_eq!(scan(b"  \t\r\n \n\t ", 1024), LastLine::Empty);
        assert_eq!(
            scan("{\"ok\":1}\n\u{00A0}\u{3000}\n  ".as_bytes(), 1024),
            LastLine::Line("{\"ok\":1}".to_owned())
        );
        assert_eq!(scan("\u{00A0}\u{3000}".as_bytes(), 1024), LastLine::Empty);

        for prefix_len in [0_usize, 1, 8191, 8192, 8193, 25_000] {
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

    #[test]
    fn stdout_outcome_enforces_strict_objective_schemas_and_forbids_spend_dollars() {
        let single = Objective::SingleDirection {
            direction: Direction::Higher,
            min_delta: None,
        };
        let cat_unranked = Objective::Catalog { rank: None };
        let cat_ranked = Objective::Catalog {
            rank: Some(MetricSpec {
                direction: Direction::Higher,
                min_delta: Some(1.0),
            }),
        };

        assert!(matches!(
            stdout_outcome(
                r#"{"status":"valid","score":12.5,"feedback":"ok","summary":"host"}"#,
                &single
            ),
            Outcome::Settled(Judgment::Valid {
                score: Score::Measure { measure },
                ..
            }) if measure == 12.5
        ));

        assert!(matches!(
            stdout_outcome(
                r#"{"status":"valid","score":12.5,"spend_dollars":0.1}"#,
                &single
            ),
            Outcome::Settled(Judgment::JudgeFault {
                fault: FaultKind::InvalidOutput,
                ..
            })
        ));

        assert!(matches!(
            stdout_outcome(
                r#"{"status":"valid","key":"bug-1","score":5.0}"#,
                &cat_unranked
            ),
            Outcome::Settled(Judgment::JudgeFault {
                fault: FaultKind::InvalidOutput,
                ..
            })
        ));

        assert!(matches!(
            stdout_outcome(r#"{"status":"valid","key":"bug-1"}"#, &cat_ranked),
            Outcome::Settled(Judgment::JudgeFault {
                fault: FaultKind::InvalidOutput,
                ..
            })
        ));

        assert!(matches!(
            stdout_outcome(
                r#"{"status":"valid","key":"bug-1","score":9.0,"withdraws":[2]}"#,
                &cat_ranked
            ),
            Outcome::Settled(Judgment::Valid {
                score: Score::Finding {
                    ref key,
                    score: Some(9.0),
                },
                ref withdraws,
                ..
            }) if key == "bug-1" && withdraws == &[2]
        ));

        assert!(matches!(
            stdout_outcome(r#"{"status":"retry","summary":"gpu busy"}"#, &single),
            Outcome::Retry { ref feedback } if feedback == "gpu busy"
        ));

        let mut pareto_spec = BTreeMap::new();
        pareto_spec.insert(
            "a".to_owned(),
            MetricSpec {
                direction: Direction::Higher,
                min_delta: None,
            },
        );
        pareto_spec.insert(
            "b".to_owned(),
            MetricSpec {
                direction: Direction::Lower,
                min_delta: None,
            },
        );
        let pareto = Objective::ParetoFrontier {
            metrics: pareto_spec,
            max_entries: None,
        };
        assert!(matches!(
            stdout_outcome(
                r#"{"status":"valid","score":{"a":1.0,"a":2.0,"b":3.0}}"#,
                &pareto
            ),
            Outcome::Settled(Judgment::JudgeFault {
                fault: FaultKind::InvalidOutput,
                ref feedback,
                ..
            }) if feedback.contains("duplicate score metric key")
        ));

        let blind_dup = duplicate_finding_for_mode("auth/jwt", 42, BatonMode::Blind, Some(0.05));
        let Judgment::Invalid {
            feedback: ref blind_fb,
            ..
        } = blind_dup
        else {
            panic!("expected invalid judgment");
        };
        assert!(
            blind_fb.contains("own entry R-42")
                && !blind_fb.contains("catalog")
                && !blind_fb.contains("withdraw")
        );

        let obs_dup = duplicate_finding_for_mode("auth/jwt", 42, BatonMode::Observe, None);
        let Judgment::Invalid {
            feedback: ref obs_fb,
            ..
        } = obs_dup
        else {
            panic!("expected invalid judgment");
        };
        assert!(obs_fb.contains("R-42") && !obs_fb.contains("withdraw"));
    }
}
