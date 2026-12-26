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

struct StreamLineAccumulator {
    max_bytes: usize,
    cur_buf: Vec<u8>,
    trailing_ws_buf: Vec<u8>,
    trailing_ws_overflowed: bool,
    cur_overflowed: bool,
    utf8_pending: [u8; 4],
    utf8_len: usize,
    last_nonempty: LastLine,
}

impl StreamLineAccumulator {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            cur_buf: Vec::new(),
            trailing_ws_buf: Vec::new(),
            trailing_ws_overflowed: false,
            cur_overflowed: false,
            utf8_pending: [0; 4],
            utf8_len: 0,
            last_nonempty: LastLine::Empty,
        }
    }

    fn push_non_ws(&mut self, bytes: &[u8]) {
        if self.cur_overflowed || bytes.is_empty() {
            return;
        }
        let needed = self
            .cur_buf
            .len()
            .saturating_add(self.trailing_ws_buf.len())
            .saturating_add(bytes.len());
        if self.trailing_ws_overflowed || needed > self.max_bytes {
            self.cur_overflowed = true;
            self.cur_buf.clear();
            self.trailing_ws_buf.clear();
            return;
        }
        if !self.trailing_ws_buf.is_empty() {
            self.cur_buf.extend_from_slice(&self.trailing_ws_buf);
            self.trailing_ws_buf.clear();
        }
        self.cur_buf.extend_from_slice(bytes);
    }

    fn push_trailing_ws(&mut self, bytes: &[u8]) {
        if self.cur_overflowed || self.trailing_ws_overflowed || bytes.is_empty() {
            return;
        }
        let needed = self
            .cur_buf
            .len()
            .saturating_add(self.trailing_ws_buf.len())
            .saturating_add(bytes.len());
        if needed <= self.max_bytes {
            self.trailing_ws_buf.extend_from_slice(bytes);
        } else {
            self.trailing_ws_buf.clear();
            self.trailing_ws_overflowed = true;
        }
    }

    fn feed_str(&mut self, text: &str) {
        if self.cur_overflowed {
            return;
        }
        let active = if self.cur_buf.is_empty() {
            text.trim_start()
        } else {
            text
        };
        if active.is_empty() {
            return;
        }
        let body = active.trim_end();
        let ws_tail = &active[body.len()..];
        if body.is_empty() {
            self.push_trailing_ws(ws_tail.as_bytes());
        } else {
            self.push_non_ws(body.as_bytes());
            self.push_trailing_ws(ws_tail.as_bytes());
        }
    }

    fn drain_pending(&mut self) {
        while self.utf8_len > 0 && !self.cur_overflowed {
            match std::str::from_utf8(&self.utf8_pending[..self.utf8_len]) {
                Ok(_) => {
                    let len = self.utf8_len;
                    let buf = self.utf8_pending;
                    self.utf8_len = 0;
                    let Ok(valid) = std::str::from_utf8(&buf[..len]) else {
                        unreachable!("verified valid UTF-8 prefix");
                    };
                    self.feed_str(valid);
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let buf = self.utf8_pending;
                        self.utf8_pending.copy_within(valid_up_to..self.utf8_len, 0);
                        self.utf8_len -= valid_up_to;
                        let Ok(valid) = std::str::from_utf8(&buf[..valid_up_to]) else {
                            unreachable!("verified valid UTF-8 prefix");
                        };
                        self.feed_str(valid);
                    } else if let Some(bad_len) = err.error_len() {
                        let buf = self.utf8_pending;
                        self.utf8_pending.copy_within(bad_len..self.utf8_len, 0);
                        self.utf8_len -= bad_len;
                        self.push_non_ws(&buf[..bad_len]);
                    } else {
                        break;
                    }
                }
            }
        }
    }

    fn feed_bytes(&mut self, mut bytes: &[u8]) {
        if self.cur_overflowed {
            return;
        }
        while !bytes.is_empty() && self.utf8_len > 0 && !self.cur_overflowed {
            assert!(
                self.utf8_len < self.utf8_pending.len(),
                "incomplete UTF-8 prefix is shorter than 4 bytes"
            );
            self.utf8_pending[self.utf8_len] = bytes[0];
            self.utf8_len += 1;
            bytes = &bytes[1..];
            self.drain_pending();
        }
        while !bytes.is_empty() && !self.cur_overflowed {
            match std::str::from_utf8(bytes) {
                Ok(valid) => {
                    self.feed_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let Ok(valid) = std::str::from_utf8(&bytes[..valid_up_to]) else {
                            unreachable!("verified valid UTF-8 prefix");
                        };
                        self.feed_str(valid);
                        bytes = &bytes[valid_up_to..];
                    }
                    if let Some(bad_len) = err.error_len() {
                        self.push_non_ws(&bytes[..bad_len]);
                        bytes = &bytes[bad_len..];
                    } else {
                        assert!(
                            bytes.len() < self.utf8_pending.len(),
                            "incomplete UTF-8 tail is shorter than 4 bytes"
                        );
                        self.utf8_pending[..bytes.len()].copy_from_slice(bytes);
                        self.utf8_len = bytes.len();
                        break;
                    }
                }
            }
        }
    }

    fn finish_line(&mut self) {
        if !self.cur_overflowed && self.utf8_len > 0 {
            let len = self.utf8_len;
            let buf = self.utf8_pending;
            self.utf8_len = 0;
            self.push_non_ws(&buf[..len]);
        }
        if self.cur_overflowed {
            self.last_nonempty = LastLine::TooLong;
        } else if !self.cur_buf.is_empty() {
            self.last_nonempty =
                LastLine::Line(String::from_utf8_lossy(&self.cur_buf).into_owned());
        }
        self.cur_buf.clear();
        self.trailing_ws_buf.clear();
        self.trailing_ws_overflowed = false;
        self.cur_overflowed = false;
        self.utf8_len = 0;
    }
}

pub(super) fn read_last_nonempty_line_stream<R: Read>(
    mut reader: R,
    max_bytes: usize,
) -> Result<LastLine, String> {
    let mut acc = StreamLineAccumulator::new(max_bytes);
    let mut chunk = [0_u8; STREAM_READ_CHUNK_BYTES];
    loop {
        let count = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("cannot read judge stdout: {err}")),
        };
        let mut slice = &chunk[..count];
        while !slice.is_empty() {
            match slice.iter().position(|&b| b == b'\n') {
                Some(pos) => {
                    acc.feed_bytes(&slice[..pos]);
                    acc.finish_line();
                    slice = &slice[pos + 1..];
                }
                None => {
                    acc.feed_bytes(slice);
                    break;
                }
            }
        }
    }
    acc.finish_line();
    Ok(acc.last_nonempty)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    struct ChunkedReader<'a> {
        data: &'a [u8],
        chunk_size: usize,
        offset: usize,
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.offset >= self.data.len() {
                return Ok(0);
            }
            let take = self
                .chunk_size
                .min(buf.len())
                .min(self.data.len() - self.offset);
            buf[..take].copy_from_slice(&self.data[self.offset..self.offset + take]);
            self.offset += take;
            Ok(take)
        }
    }

    #[test]
    fn stream_last_line_reader_handles_split_trailing_ws_crlf_eof_and_leading_ws() {
        let scan = |bytes: &[u8], cap: usize| -> LastLine {
            match read_last_nonempty_line_stream(Cursor::new(bytes), cap) {
                Ok(res) => res,
                Err(err) => panic!("read_last_nonempty_line_stream: {err}"),
            }
        };

        let mut crlf_prod = vec![b'a'; 8190];
        crlf_prod.push(b'\n');
        let prod_payload = "v".repeat(JUDGE_VERDICT_LINE_BYTES_MAX);
        crlf_prod.extend_from_slice(prod_payload.as_bytes());
        crlf_prod.extend_from_slice(b"\r\n");
        assert_eq!(
            scan(&crlf_prod, JUDGE_VERDICT_LINE_BYTES_MAX),
            LastLine::Line(prod_payload)
        );

        let exact_cap = 20_000_usize;
        let payload = "v".repeat(exact_cap);
        let mut split_spaces = vec![b'a'; 4573];
        split_spaces.push(b'\n');
        split_spaces.extend_from_slice(payload.as_bytes());
        split_spaces.extend_from_slice(b"   \r\n\n");
        assert_eq!(
            scan(&split_spaces, exact_cap),
            LastLine::Line(payload.clone())
        );

        let mut eof_trailing = payload.as_bytes().to_vec();
        eof_trailing.extend_from_slice(b"   \t\r");
        assert_eq!(
            scan(&eof_trailing, exact_cap),
            LastLine::Line(payload.clone())
        );

        let mut leading_and_unicode = String::from("   \t\u{00A0}\u{3000}");
        leading_and_unicode.push_str(&payload);
        leading_and_unicode.push_str("\u{00A0}\u{3000} \r\n");
        assert_eq!(
            scan(leading_and_unicode.as_bytes(), exact_cap),
            LastLine::Line(payload.clone())
        );

        let small_cap = 16;
        let small_payload = "x".repeat(small_cap);
        let small_line = format!(" \u{00A0}{small_payload}\u{3000} \r\n");
        for chunk_size in [1, 2, 3, 5] {
            let reader = ChunkedReader {
                data: small_line.as_bytes(),
                chunk_size,
                offset: 0,
            };
            let res = match read_last_nonempty_line_stream(reader, small_cap) {
                Ok(res) => res,
                Err(err) => panic!("chunked read failed: {err}"),
            };
            assert_eq!(
                res,
                LastLine::Line(small_payload.clone()),
                "failed at chunk_size={chunk_size}"
            );
        }

        let interior_over = format!("{}  z\n", "x".repeat(small_cap - 1));
        assert_eq!(scan(interior_over.as_bytes(), small_cap), LastLine::TooLong);

        let interior_exact = format!("{} z\n", "x".repeat(small_cap - 2));
        for chunk_size in [1, 2, 7] {
            let reader = ChunkedReader {
                data: interior_exact.as_bytes(),
                chunk_size,
                offset: 0,
            };
            let res = match read_last_nonempty_line_stream(reader, small_cap) {
                Ok(res) => res,
                Err(err) => panic!("chunked interior exact failed: {err}"),
            };
            assert_eq!(
                res,
                LastLine::Line(format!("{} z", "x".repeat(small_cap - 2)))
            );
        }
    }
}
