use swdscope_core::TerminalLine;

/// A single waveform data point parsed from a zero-config text stream (Teleplot or CSV).
#[derive(Debug, Clone, PartialEq)]
pub struct TextSample {
    pub name: String,
    pub timestamp_s: f64,
    /// True when `timestamp_s` came from a Teleplot/CSV timestamp column rather than
    /// synthetic host-arrival time. The pipeline uses this to normalize device clocks.
    pub has_device_timestamp: bool,
    pub value: f64,
    pub unit: Option<String>,
}

/// Output item emitted by `TextStreamDecoder`.
#[derive(Debug, Clone)]
pub enum TextOutput {
    Samples(Vec<TextSample>),
    Log(TerminalLine),
}

enum TeleplotValue {
    Scalar(TextSample),
    Xy {
        name: String,
        x: f64,
        y: f64,
        unit: Option<String>,
    },
}

/// Tier 1 zero-config text stream parser.
///
/// Automatically separates:
/// - **Teleplot lines**: `>iq:1.24`, `>iq:12345:1.24§A`, legacy `|V`, and
///   official flags such as `|g`, `|xy` (expanded to `.x`/`.y` channels),
///   `|log`/`|t` (kept as terminal logs).
/// - **Headered CSV lines**: `t,iq,id` followed by `0.001,1.2,0.03`; sparse
///   cells, non-finite cells and non-numeric status columns skip only the
///   affected cell instead of discarding the whole row. A CSV header is one
///   physical line: embedded CR/LF are rejected.
/// - **Normal firmware logs**: forwarded unmodified to the terminal panel
///   (leading/trailing spaces are preserved; a single trailing CR line ending
///   is removed by the stream splitter).
///
/// CSV schema establishment rules:
/// - With no active schema, only a time-first header (`time`, `time_s`,
///   `timestamp`, ... with plausible, non-numeric channel names) is accepted
///   implicitly. Ordinary `#` comments are never headers; a `# time_s,...`
///   comment is accepted only because it is a time-first header.
/// - Outside those time-first headers, a fresh stream implicitly accepts only
///   plain identifier-like column lists (`iq,id`, `i,温度℃,状态`). Rows with
///   spaces, brackets, colons, slashes, quoting or prose punctuation such as
///   `INFO:boot,ready`, `WARN:motor,overheat` or `ERROR:timeout,retrying` stay
///   logs and never install a schema. Simple comma-separated English prose
///   that happens to consist only of identifiers (for example `motor,ok`) is
///   still inherently ambiguous and may be recognized as a header; use an
///   explicit `# columns:` / `# header:` directive when the stream could emit
///   such log lines.
/// - Any other non-time-first header is accepted through the explicit
///   `# columns:` / `# header:` directive, or immediately after
///   [`TextStreamDecoder::reset_csv_headers`].
/// - Once a schema exists, ordinary log lines never replace it; only an
///   explicit directive or reset does.
/// - Rows with only a numeric time cell and non-empty non-numeric channel text
///   (for example `123,INFO,boot`) remain logs instead of being swallowed as
///   sparse CSV rows.
pub struct TextStreamDecoder {
    source_name: String,
    line_buf: Vec<u8>,
    discarding_long_line: bool,
    csv_headers: Option<Vec<String>>,
    /// `reset_csv_headers` explicitly permits the next non-time-first header
    /// to be recognised. A fresh decoder does not accept arbitrary generic
    /// headers because ordinary comma-separated logs are indistinguishable
    /// from them.
    allow_generic_header: bool,
    last_synthetic_s: Option<f64>,
    synthetic_step_s: f64,
}

const MAX_TEXT_LINE_BUF_BYTES: usize = 16 * 1024;
/// Timestamp-less lines arriving in the same host poll/chunk have no per-line device
/// timing; advance by only one microsecond so a burst never drifts seconds ahead of host time.
const DEFAULT_SYNTHETIC_STEP_S: f64 = 1e-6;

impl TextStreamDecoder {
    pub fn new(source_name: impl Into<String>) -> Self {
        Self {
            source_name: source_name.into(),
            line_buf: Vec::new(),
            discarding_long_line: false,
            csv_headers: None,
            allow_generic_header: false,
            last_synthetic_s: None,
            synthetic_step_s: DEFAULT_SYNTHETIC_STEP_S,
        }
    }

    /// Feeds raw bytes (from RTT Channel 0 or UART) and emits parsed telemetry and/or log lines.
    pub fn feed_bytes(&mut self, bytes: &[u8], host_now_s: f64) -> Vec<TextOutput> {
        self.feed_bytes_inner(bytes, host_now_s, None, None)
    }

    /// Feeds raw bytes together with the host arrival window for this batch.
    ///
    /// Timestamp-less Teleplot/CSV sample rows are distributed linearly across
    /// `[host_start_s, host_end_s]` by the newline's byte position in this
    /// batch, giving burst samples arrival ordering instead of one instant.
    /// Device-timestamped samples keep their device timestamp. Ordinary logs
    /// (including headers and textual Teleplot `|log`/`|t` lines) are stamped
    /// at `host_end_s`, not interpolated.
    ///
    /// A valid window requires both bounds finite with `end > start`. Otherwise
    /// this falls back to `feed_bytes(bytes, host_end_s)` when the end is finite,
    /// or to `feed_bytes(bytes, host_start_s)` when only the start is finite.
    /// When both bounds are non-finite the fallback is the last synthetic
    /// timestamp (or 0.0). Synthetic timestamps are always capped at the
    /// fallback/window end so a burst of timestamp-less lines can never walk
    /// past the real host time. Logs always receive the finite batch end.
    pub fn feed_bytes_with_host_window(
        &mut self,
        bytes: &[u8],
        host_start_s: f64,
        host_end_s: f64,
    ) -> Vec<TextOutput> {
        if host_start_s.is_finite() && host_end_s.is_finite() && host_end_s > host_start_s {
            self.feed_bytes_inner(
                bytes,
                host_end_s,
                Some((host_start_s, host_end_s)),
                Some(host_end_s),
            )
        } else {
            let fallback = if host_end_s.is_finite() && host_end_s >= 0.0 {
                host_end_s
            } else if host_start_s.is_finite() && host_start_s >= 0.0 {
                host_start_s
            } else {
                self.last_synthetic_s
                    .filter(|ts| ts.is_finite())
                    .unwrap_or(0.0)
            };
            self.feed_bytes_inner(bytes, fallback, None, Some(fallback))
        }
    }

    fn feed_bytes_inner(
        &mut self,
        bytes: &[u8],
        mut host_now_s: f64,
        host_window: Option<(f64, f64)>,
        synthetic_cap_s: Option<f64>,
    ) -> Vec<TextOutput> {
        if !host_now_s.is_finite() {
            host_now_s = self
                .last_synthetic_s
                .filter(|ts| ts.is_finite())
                .unwrap_or(0.0);
        }
        let mut out = Vec::new();
        for (idx, &byte) in bytes.iter().enumerate() {
            if self.discarding_long_line {
                if byte == b'\n' {
                    self.discarding_long_line = false;
                }
                continue;
            }
            if byte == b'\n' {
                // Decode only complete lines so multi-byte UTF-8 sequences split across UART
                // chunks are reassembled instead of becoming permanent U+FFFD.
                let mut line_bytes = std::mem::take(&mut self.line_buf);
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                let line_host_s = host_window.map_or(host_now_s, |(start, end)| {
                    let fraction = (idx + 1) as f64 / bytes.len().max(1) as f64;
                    start + (end - start) * fraction
                });
                if !line.trim().is_empty()
                    && let Some(item) = self.parse_line_with_host(
                        &line,
                        host_now_s,
                        Some(line_host_s),
                        synthetic_cap_s,
                    )
                {
                    out.push(item);
                }
                continue;
            }
            let allowed_trailing_cr =
                byte == b'\r' && self.line_buf.len() == MAX_TEXT_LINE_BUF_BYTES;
            if self.line_buf.len() >= MAX_TEXT_LINE_BUF_BYTES && !allowed_trailing_cr {
                // Drop the whole overlong line without buffering it. Stay in
                // discard mode until its newline arrives so one noisy UART
                // burst cannot allocate an unbounded String/TerminalLine.
                self.line_buf.clear();
                self.discarding_long_line = true;
                out.push(TextOutput::Log(TerminalLine {
                    timestamp_s: host_window.map_or(host_now_s, |(_, end)| end),
                    source: self.source_name.clone(),
                    text: "[WARN] Discarded a text line longer than 16KB (check baudrate or load protocol.yaml)".into(),
                }));
                continue;
            }
            self.line_buf.push(byte);
        }
        out
    }

    fn next_synthetic_ts(
        &mut self,
        host_now_s: f64,
        preferred_s: Option<f64>,
        cap_s: Option<f64>,
    ) -> f64 {
        let candidate = preferred_s.unwrap_or(host_now_s);
        let base = if candidate.is_finite() {
            candidate.max(0.0)
        } else {
            0.0
        };
        let mut ts = match self.last_synthetic_s {
            Some(last) if base <= last + 1e-9 => last + self.synthetic_step_s,
            _ => base,
        };
        if let Some(cap) = cap_s.filter(|cap| cap.is_finite()) {
            ts = ts.min(cap.max(0.0));
        }
        self.last_synthetic_s = Some(ts);
        ts
    }

    /// Forgets the current CSV schema so the next header-looking row may
    /// establish a new one. Ordinary log lines never overwrite existing CSV
    /// headers without this explicit reset (or a `#` header directive).
    pub fn reset_csv_headers(&mut self) {
        self.csv_headers = None;
        self.allow_generic_header = true;
    }

    /// Discards any buffered partial line and exits overlong-line discard mode.
    ///
    /// The next fed bytes start a fresh line. This preserves the active CSV
    /// schema and the synthetic-timestamp watermark (so timestamp-less samples
    /// after a pause/clear remain monotonic relative to earlier ones). Call
    /// this when the transport pauses or the capture buffer is cleared, where
    /// the old partial line will never receive its terminating newline.
    pub fn discard_partial_line(&mut self) {
        self.line_buf.clear();
        self.discarding_long_line = false;
    }

    pub fn parse_line(&mut self, line: &str, host_now_s: f64) -> Option<TextOutput> {
        self.parse_line_with_host(line, host_now_s, None, None)
    }

    fn parse_line_with_host(
        &mut self,
        line: &str,
        mut host_now_s: f64,
        mut line_host_s: Option<f64>,
        synthetic_cap_s: Option<f64>,
    ) -> Option<TextOutput> {
        // Sanitize host timing at the public entry point too: `parse_line` can
        // be called directly without passing through `feed_bytes_inner`, and a
        // NaN/Inf host timestamp must never leak into logs or synthetic samples.
        if !host_now_s.is_finite() {
            host_now_s = self
                .last_synthetic_s
                .filter(|ts| ts.is_finite())
                .unwrap_or(0.0);
        }
        if let Some(host) = line_host_s
            && !host.is_finite()
        {
            line_host_s = Some(host_now_s);
        }
        // `parse_line` accepts exactly one physical line. The stream splitter
        // removes CR/LF before calling this helper; a direct caller passing an
        // embedded newline (for example a whole CSV snippet) is rejected so it
        // can never establish a schema containing control characters.
        let logical = line.strip_suffix('\r').unwrap_or(line);
        if logical.contains('\n') {
            return None;
        }
        let has_embedded_line_breaks = logical.contains('\r');
        // Strip a leading UTF-8 BOM before trimming; trimming first would leave
        // the space after the BOM and hide a valid `>telemetry` prefix.
        let had_bom = logical.starts_with('\u{feff}');
        let without_bom = logical.strip_prefix('\u{feff}').unwrap_or(logical);
        let trimmed = without_bom.trim();
        if trimmed.is_empty() {
            return None;
        }

        // 1. Teleplot syntax: `>name:value`, `>name:ts_ms:value§unit|flag`.
        if !has_embedded_line_breaks {
            if let Some(rest) = trimmed.strip_prefix('>') {
                match parse_teleplot_body(rest) {
                    Some(TeleplotValue::Scalar(mut sample)) => {
                        if !sample.has_device_timestamp {
                            sample.timestamp_s =
                                self.next_synthetic_ts(host_now_s, line_host_s, synthetic_cap_s);
                        }
                        return Some(TextOutput::Samples(vec![sample]));
                    }
                    Some(TeleplotValue::Xy { name, x, y, unit }) => {
                        // Scalar telemetry model: expose an official Teleplot XY
                        // point as two matched channels sharing one arrival time.
                        // Selecting `<name>.y` vs `<name>.x` in the XY panel
                        // reproduces the intended Lissajous/XY plot without
                        // misinterpreting x as a millisecond timestamp.
                        let ts = self.next_synthetic_ts(host_now_s, line_host_s, synthetic_cap_s);
                        return Some(TextOutput::Samples(vec![
                            TextSample {
                                name: format!("{name}.x"),
                                timestamp_s: ts,
                                has_device_timestamp: false,
                                value: x,
                                unit: unit.clone(),
                            },
                            TextSample {
                                name: format!("{name}.y"),
                                timestamp_s: ts,
                                has_device_timestamp: false,
                                value: y,
                                unit,
                            },
                        ]));
                    }
                    // `|log` / `|t` are textual Teleplot events: preserve the
                    // complete line as a terminal log instead of fabricating a
                    // numeric sample. Other malformed `>` lines also stay logs.
                    None => {}
                }
            }

            // 2. CSV header auto-detection (e.g. `time,iq,id` or `# time,iq,id`)
            // Only `# columns:` / `# header:` directives may switch an already
            // established CSV schema. Ordinary `# WARN,...` comments and rows whose
            // first column merely looks like a time header are logs.
            let explicit_header = csv_header_directive(trimmed);
            let csv_candidate = explicit_header
                .or_else(|| trimmed.strip_prefix('#').map(str::trim))
                .unwrap_or(trimmed);
            if csv_candidate.contains(',')
                && let Some(cols) = parse_csv_fields(csv_candidate)
                && cols.len() >= 2
            {
                if explicit_header.is_none()
                    && let Some(headers) = self.csv_headers.clone()
                {
                    if cols.iter().all(|column| column.value.trim().is_empty()) {
                        // Sparse CSV row of only empty cells (`,`, `,,`): neither
                        // a sample row nor a log line.
                        return None;
                    }
                    {
                        // Map only the columns declared by the current header.
                        // Surplus cells (status flags, diagnostic counters, or a
                        // trailing comma) are ignored rather than invalidating the
                        // whole row and discarding valid numeric prefix channels.
                        let mut vals: Vec<Option<f64>> = Vec::with_capacity(headers.len());
                        let mut numeric_cells = 0usize;
                        let mut signal_numeric_cells = 0usize;
                        let mut nonnumeric_text_cells = 0usize;
                        let time_first_header = time_header_scale(&headers[0]).is_some();
                        for (column_index, column) in cols.iter().take(headers.len()).enumerate() {
                            let text = column.value.trim();
                            if text.is_empty() {
                                vals.push(None);
                                continue;
                            }
                            match text.parse::<f64>() {
                                Ok(value) => {
                                    // NaN/Inf are explicitly numeric but not
                                    // representable samples: mark only this cell
                                    // missing and preserve the remaining channels.
                                    numeric_cells += 1;
                                    if !(time_first_header && column_index == 0) {
                                        signal_numeric_cells += 1;
                                    }
                                    vals.push(value.is_finite().then_some(value));
                                }
                                // Text/status columns (state=RUN, OK, ...) do not
                                // invalidate numeric channels in the same row.
                                Err(_) => {
                                    if !(time_first_header && column_index == 0) {
                                        nonnumeric_text_cells += 1;
                                    }
                                    vals.push(None);
                                }
                            }
                        }
                        // Only treat the line as CSV data when at least one cell
                        // actually parses as a number. Pure prose/status/log lines
                        // such as `INFO,boot,ready` fall through to log handling
                        // and can never overwrite established headers.
                        if numeric_cells > 0 {
                            vals.resize(headers.len(), None);
                            let time_scale = time_header_scale(&headers[0]);
                            let has_time_col = time_scale.is_some();
                            let (ts, has_device_timestamp) = if let Some(scale) = time_scale {
                                if let Some(raw_ts) = vals[0] {
                                    (raw_ts * scale, true)
                                } else {
                                    // Missing time cell: use the batch arrival
                                    // window for this row (or monotonic fallback).
                                    (
                                        self.next_synthetic_ts(
                                            host_now_s,
                                            line_host_s,
                                            synthetic_cap_s,
                                        ),
                                        false,
                                    )
                                }
                            } else {
                                (
                                    self.next_synthetic_ts(
                                        host_now_s,
                                        line_host_s,
                                        synthetic_cap_s,
                                    ),
                                    false,
                                )
                            };
                            let start_idx = usize::from(has_time_col);
                            let mut samples = Vec::new();
                            for (i, value) in vals.iter().enumerate().skip(start_idx) {
                                if let Some(value) = value {
                                    samples.push(TextSample {
                                        name: headers[i].clone(),
                                        timestamp_s: ts,
                                        has_device_timestamp,
                                        value: *value,
                                        unit: None,
                                    });
                                }
                            }
                            if !samples.is_empty() {
                                return Some(TextOutput::Samples(samples));
                            }
                            if signal_numeric_cells == 0 && nonnumeric_text_cells > 0 {
                                // Only the time cell parsed numerically and the
                                // declared channel/text cells are prose: this is a
                                // log line, not a sparse CSV data row.
                            } else {
                                // Numerically data-like but no finite signal cell
                                // (e.g. `1,,` or `0,nan`): valid sparse row, not a log.
                                return None;
                            }
                        }
                    }
                }

                // Header recognition. Trailing empty header cells from a trailing
                // comma are ignored. Once headers exist only the explicit
                // `# columns:` / `# header:` directive may switch the schema;
                // callers can also call `reset_csv_headers`. A time-looking first
                // cell or `# WARN,...` alone never replaces an active schema.
                let header_cols = trim_trailing_empty_csv_columns(&cols);
                if header_cols.len() >= 2 && is_csv_header_row(header_cols) {
                    let time_first = time_header_scale(header_cols[0].value.trim()).is_some();
                    let is_comment = trimmed.starts_with('#');
                    let implicit_allowed = self.csv_headers.is_none()
                        && (without_bom == trimmed || had_bom || time_first)
                        && if is_comment {
                            // Ordinary `#` comments are never headers. A comment
                            // that is explicitly a time-first header remains the
                            // historical `# timestamp_s,...` format.
                            time_first
                        } else {
                            time_first
                                || self.allow_generic_header
                                || looks_like_plain_generic_header(header_cols)
                        };
                    if explicit_header.is_some() || implicit_allowed {
                        self.csv_headers = Some(
                            header_cols
                                .iter()
                                .map(|s| csv_unescape_header_name(&s.value))
                                .collect(),
                        );
                        self.allow_generic_header = false;
                        return Some(TextOutput::Log(TerminalLine {
                            timestamp_s: host_now_s,
                            source: self.source_name.clone(),
                            text: trimmed.to_string(),
                        }));
                    }
                }
            }
        }
        // 3. Regular log line. Embedded CR/LF in a log are shown as spaces so
        // progress updates remain visible instead of being silently dropped.
        let display_text = if has_embedded_line_breaks {
            logical
                .chars()
                .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
                .collect::<String>()
        } else {
            logical.to_string()
        };
        Some(TextOutput::Log(TerminalLine {
            timestamp_s: host_now_s,
            source: self.source_name.clone(),
            text: display_text,
        }))
    }
}

#[derive(Debug, Clone)]
struct CsvField {
    value: String,
    quoted: bool,
}

/// Minimal RFC-4180-style single-line CSV parser: quoted fields may contain
/// commas and doubled quotes (`""`). Returns `None` for malformed quoting so the
/// caller can preserve the line as a regular log instead of losing it.
fn parse_csv_fields(line: &str) -> Option<Vec<CsvField>> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut field_quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        if after_quote {
            if ch == ',' {
                fields.push(CsvField {
                    value: cur,
                    quoted: true,
                });
                cur = String::new();
                after_quote = false;
                field_quoted = false;
            } else if ch != ' ' && ch != '\t' {
                return None;
            }
            continue;
        }
        match ch {
            ',' => {
                fields.push(CsvField {
                    value: if field_quoted {
                        cur
                    } else {
                        cur.trim().to_string()
                    },
                    quoted: field_quoted,
                });
                cur = String::new();
                field_quoted = false;
            }
            '"' => {
                if cur.trim().is_empty() && !field_quoted {
                    cur.clear();
                    in_quotes = true;
                    field_quoted = true;
                } else {
                    return None;
                }
            }
            _ => cur.push(ch),
        }
    }
    if in_quotes {
        return None;
    }
    fields.push(CsvField {
        value: if field_quoted {
            cur
        } else {
            cur.trim().to_string()
        },
        quoted: field_quoted,
    });
    Some(fields)
}

fn is_csv_header_row(cols: &[CsvField]) -> bool {
    if cols.len() < 2 || cols.iter().all(|c| c.value.trim().is_empty()) {
        return false;
    }
    // No header column may contain CR/LF or any other control character.
    if cols.iter().any(|c| c.value.chars().any(char::is_control)) {
        return false;
    }
    let valid_name = |c: &CsvField| {
        let name = c.value.trim();
        !name.is_empty()
            && !name.chars().any(char::is_control)
            && (c.quoted
                || csv_unescape_header_name(name) != name
                || (name.starts_with('\'') && name.len() > 1)
                || is_valid_csv_header_name(name))
    };
    if time_header_scale(cols[0].value.trim()).is_some() {
        // A time-first row is the only implicit schema. Every channel name
        // must still look like a header (not a bare number such as `time,123`)
        // and quoted Unicode/spaced names remain accepted.
        return cols.iter().all(valid_name);
    }
    cols.iter().all(valid_name)
}

/// Conservative implicit recognition for legacy non-time-first headers.
///
/// Arbitrary comma-separated firmware logs (`INFO,boot,ready`,
/// `INFO:boot,ready`, `WARN:motor,overheat`, `ERROR:timeout,retrying`,
/// `[INFO] motor boot,ok`, ...) must never establish a schema. A fresh stream
/// therefore accepts only plain identifier-like columns: Unicode letters and
/// digits plus `_`, `°`, `µ`/`μ`, `℃` and `%` (no spaces, brackets, quoting,
/// colons, slashes, prose punctuation or log-level prefix), for example
/// `iq,id` or `i,温度℃,状态`. Simple all-identifier English prose such as
/// `motor,ok` is inherently indistinguishable from a legacy header and is
/// still accepted implicitly; use explicit `# columns:`/`# header:` directives
/// or `reset_csv_headers()` to declare a schema unambiguously or document
/// that such comma logs will be treated as logs.
fn looks_like_plain_generic_header(cols: &[CsvField]) -> bool {
    if cols.len() < 2 || cols.iter().any(|c| c.quoted) {
        return false;
    }
    let first = cols[0].value.trim().to_ascii_lowercase();
    if matches!(
        first.as_str(),
        "info"
            | "warn"
            | "warning"
            | "error"
            | "err"
            | "debug"
            | "trace"
            | "log"
            | "notice"
            | "fatal"
    ) {
        return false;
    }
    cols.iter().all(|c| {
        let name = c.value.trim();
        !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '°' | 'µ' | 'μ' | '℃' | '%'))
            && is_valid_csv_header_name(name)
    })
}

/// Returns the column list from an explicit schema-switch directive. Only
/// comments beginning with `columns:` or `header:` (case-insensitive) qualify.
fn csv_header_directive(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('#')?.trim_start();
    for prefix in ["columns:", "header:"] {
        if rest
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return Some(rest[prefix.len()..].trim());
        }
    }
    None
}

fn trim_trailing_empty_csv_columns(cols: &[CsvField]) -> &[CsvField] {
    let mut end = cols.len();
    while end > 0 && cols[end - 1].value.trim().is_empty() {
        end -= 1;
    }
    &cols[..end]
}

fn is_csv_formula_prefix(ch: char) -> bool {
    matches!(ch, '=' | '+' | '-' | '@' | '\t' | '\r')
}

/// Inverse of `swdscope_timeseries::csv_escape_field` for an already
/// unquoted header name. Keep in sync with the timeseries crate (protocol is
/// the lower layer and intentionally does not depend on that crate).
fn csv_unescape_header_name(field: &str) -> String {
    if let Some(remainder) = field.strip_prefix('\'')
        && remainder
            .trim_start_matches(|c: char| c == '\'' || c.is_whitespace())
            .chars()
            .next()
            .is_some_and(is_csv_formula_prefix)
    {
        return remainder.to_string();
    }
    field.to_string()
}

fn parse_teleplot_body(body: &str) -> Option<TeleplotValue> {
    let body = body.trim();
    let (before_pipe, pipe_suffix) = match body.split_once('|') {
        Some((main, suffix)) => (main.trim(), Some(suffix)),
        None => (body, None),
    };
    // Official Teleplot units follow `§` (e.g. `...:25.3§°C`). Preserve the
    // historical `|A` / `|V` syntax as a legacy custom-unit extension.
    let (main_part, official_unit) = match before_pipe.split_once('§') {
        Some((main, unit)) => (main.trim(), Some(unit.trim())),
        None => (before_pipe, None),
    };
    let mut unit = official_unit.filter(|u| !u.is_empty()).map(str::to_string);
    let mut xy = false;
    if let Some(suffix) = pipe_suffix {
        for raw_token in suffix.split('|') {
            let token = raw_token.trim();
            if token.is_empty() {
                continue;
            }
            let (flag, attached_unit) = match token.split_once('§') {
                Some((flag, attached)) => (flag.trim(), Some(attached.trim())),
                None => (token, None),
            };
            if let Some(attached) = attached_unit.filter(|u| !u.is_empty()) {
                match &mut unit {
                    Some(existing) if existing != attached => return None,
                    Some(_) => {}
                    None => unit = Some(attached.to_string()),
                }
            }
            match flag.to_ascii_lowercase().as_str() {
                "" => {}
                // `g` is Teleplot's ordinary graph marker (no special action).
                "g" => {}
                "xy" => xy = true,
                // Textual log/event flags are not numeric samples. Returning
                // None lets the caller preserve the complete line as a log.
                "log" | "t" => return None,
                _ => {
                    // Legacy custom unit (`|A`, `|°C`) when no official unit
                    // was given; reject unknown trailing flags alongside a
                    // declared unit rather than silently changing its meaning.
                    if unit.is_none() {
                        unit = Some(flag.to_string());
                    } else {
                        return None;
                    }
                }
            }
        }
    }

    let parts: Vec<&str> = main_part.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let name = parts[0].trim();
    if name.is_empty() {
        return None;
    }
    if xy {
        if parts.len() != 3 {
            return None;
        }
        let x: f64 = parts[1].trim().parse().ok()?;
        let y: f64 = parts[2].trim().parse().ok()?;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        return Some(TeleplotValue::Xy {
            name: name.to_string(),
            x,
            y,
            unit,
        });
    }

    if parts.len() == 3 {
        // `>name:timestamp_ms:value` (Teleplot wire spec uses milliseconds)
        let ts_ms: f64 = parts[1].trim().parse().ok()?;
        let val: f64 = parts[2].trim().parse().ok()?;
        if !ts_ms.is_finite() || !val.is_finite() {
            return None;
        }
        Some(TeleplotValue::Scalar(TextSample {
            name: name.to_string(),
            timestamp_s: ts_ms * 0.001,
            has_device_timestamp: true,
            value: val,
            unit,
        }))
    } else {
        // `>name:value`
        let val: f64 = parts[1].trim().parse().ok()?;
        if !val.is_finite() {
            return None;
        }
        Some(TeleplotValue::Scalar(TextSample {
            name: name.to_string(),
            timestamp_s: 0.0,
            has_device_timestamp: false,
            value: val,
            unit,
        }))
    }
}

/// Header names may contain Unicode letters (e.g. 中文/μ), digits, units and
/// spaces, but must contain at least one alphabetic character so pure numbers
/// and punctuation-only log lines are not mistaken for a schema.
fn is_valid_csv_header_name(s: &str) -> bool {
    let mut has_letter = false;
    for ch in s.chars() {
        if ch.is_alphabetic() || (!ch.is_ascii() && !ch.is_control() && !ch.is_whitespace()) {
            has_letter = true;
        } else if !(ch.is_numeric()
            || ch.is_whitespace()
            || matches!(
                ch,
                '_' | '.' | '-' | '[' | ']' | '(' | ')' | '%' | '°' | 'µ' | ':' | '/'
            ))
        {
            return false;
        }
    }
    has_letter
}

fn time_header_scale(h: &str) -> Option<f64> {
    let lower = h.trim().to_ascii_lowercase();
    match lower.as_str() {
        "t" | "time" | "time_s" | "ts" | "timestamp" | "timestamp_s" => Some(1.0),
        "t_ms" | "time_ms" | "timestamp_ms" => Some(0.001),
        "t_us" | "time_us" | "timestamp_us" => Some(1e-6),
        "t_ns" | "time_ns" | "timestamp_ns" => Some(1e-9),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_teleplot_and_regular_logs() {
        let mut dec = TextStreamDecoder::new("RTT Ch0");
        let stream = b"[INFO] Motor boot\n>iq:1.25\n>id:2500:-0.04|A\n[WARN] High temp\n";
        let out = dec.feed_bytes(stream, 1.0);
        assert_eq!(out.len(), 4);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "[INFO] Motor boot"));
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].name, "iq");
                assert!((s[0].value - 1.25).abs() < 1e-6);
                assert!(!s[0].has_device_timestamp);
            }
            _ => panic!("expected teleplot sample"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].name, "id");
                assert!((s[0].timestamp_s - 2.5).abs() < 1e-6);
                assert!((s[0].value - (-0.04)).abs() < 1e-6);
                assert!(s[0].has_device_timestamp);
                assert_eq!(s[0].unit.as_deref(), Some("A"));
            }
            _ => panic!("expected teleplot timestamped sample"),
        }
        assert!(matches!(&out[3], TextOutput::Log(l) if l.text == "[WARN] High temp"));
    }

    #[test]
    fn parses_headered_csv_stream() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = b"time_s,iq,vbus\n0.010,2.5,24.1\n0.020,3.1,23.9\n";
        let out = dec.feed_bytes(stream, 0.0);
        assert_eq!(out.len(), 3);
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert!((s[0].timestamp_s - 0.010).abs() < 1e-6);
                assert!((s[0].value - 2.5).abs() < 1e-6);
                assert!(s[0].has_device_timestamp);
                assert_eq!(s[1].name, "vbus");
                assert!((s[1].value - 24.1).abs() < 1e-6);
            }
            _ => panic!("expected csv samples"),
        }
    }

    #[test]
    fn multiple_timestampless_lines_get_monotonic_synthetic_timestamps() {
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b">iq:1\n>iq:2\n>iq:3\n", 10.0);
        let ts: Vec<f64> = out
            .iter()
            .filter_map(|o| match o {
                TextOutput::Samples(s) => Some(s[0].timestamp_s),
                _ => None,
            })
            .collect();
        assert_eq!(ts.len(), 3);
        assert!(ts.windows(2).all(|w| w[1] > w[0]), "timestamps: {ts:?}");
        assert!((ts[0] - 10.0).abs() < 1e-9);

        let mut csv = TextStreamDecoder::new("UART");
        let out = csv.feed_bytes(b"iq,id\n1.0,2.0\n3.0,4.0\n", 20.0);
        let mut row_ts = Vec::new();
        for item in out {
            if let TextOutput::Samples(s) = item {
                row_ts.push(s[0].timestamp_s);
                assert!(s.iter().all(|p| p.timestamp_s == s[0].timestamp_s));
            }
        }
        assert_eq!(row_ts.len(), 2);
        assert!(row_ts[1] > row_ts[0]);
    }

    #[test]
    fn supports_millisecond_and_microsecond_time_columns() {
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b"time_ms,iq\n10,1.0\n20,2.0\n", 0.0);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                TextOutput::Samples(s) => Some(s[0].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples.len(), 2);
        assert!((samples[0].timestamp_s - 0.010).abs() < 1e-9);
        assert!((samples[1].timestamp_s - 0.020).abs() < 1e-9);
        assert_eq!(samples[0].name, "iq");
    }

    #[test]
    fn reassembles_utf8_split_across_chunks() {
        let mut dec = TextStreamDecoder::new("UART");
        let bytes = "温度正常\n".as_bytes();
        let mut out = dec.feed_bytes(&bytes[..2], 1.0);
        out.extend(dec.feed_bytes(&bytes[2..], 1.0));
        match &out[0] {
            TextOutput::Log(l) => assert_eq!(l.text, "温度正常"),
            _ => panic!("expected log"),
        }
    }

    #[test]
    fn overlong_terminated_line_is_discarded_without_becoming_a_log_sample() {
        let mut dec = TextStreamDecoder::new("UART");
        let mut input = vec![b'A'; 100_000];
        input.push(b'\n');
        input.extend_from_slice(b"after\n");
        let out = dec.feed_bytes(&input, 1.0);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.contains("longer than 16KB")));
        assert!(matches!(&out[1], TextOutput::Log(l) if l.text == "after"));
        assert!(dec.line_buf.is_empty());
        assert!(!dec.discarding_long_line);
    }

    #[test]
    fn csv_quoted_fields_and_empty_cells_skip_only_missing_channels() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "# timestamp_s,\"motor,current\",\"say\"\"hi\",proto:motor iq\n",
            "0,1.5,2.5,3.5\n",
            "1,4.5,,\n",
            "2,,5.5,\n",
            "3,,,\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        // header + row0(3 samples) + row1(1) + row2(1); row3 has no signal
        // cells and is consumed silently (not downgraded to a log line).
        assert_eq!(out.len(), 4, "out={out:?}");
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.starts_with("# timestamp_s")));
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 3);
                assert_eq!(s[0].name, "motor,current");
                assert!((s[0].value - 1.5).abs() < 1e-12);
                assert_eq!(s[1].name, "say\"hi");
                assert!((s[1].value - 2.5).abs() < 1e-12);
                assert_eq!(s[2].name, "proto:motor iq");
                assert!((s[2].value - 3.5).abs() < 1e-12);
                assert!(
                    s.iter()
                        .all(|p| p.has_device_timestamp && p.timestamp_s == 0.0)
                );
            }
            _ => panic!("expected row0 samples"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "motor,current");
                assert_eq!(s[0].timestamp_s, 1.0);
                assert!((s[0].value - 4.5).abs() < 1e-12);
            }
            _ => panic!("expected row1 sample"),
        }
        match &out[3] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "say\"hi");
                assert_eq!(s[0].timestamp_s, 2.0);
                assert!((s[0].value - 5.5).abs() < 1e-12);
            }
            _ => panic!("expected row2 sample"),
        }
    }

    #[test]
    fn csv_missing_time_cell_uses_synthetic_host_time_and_keeps_channel_values() {
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b"timestamp_s,iq,vbus\n,1.5,\n1.0,2.5,24.0\n", 10.5);
        assert_eq!(out.len(), 3);
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "iq");
                assert!((s[0].value - 1.5).abs() < 1e-12);
                assert!((s[0].timestamp_s - 10.5).abs() < 1e-12);
                assert!(!s[0].has_device_timestamp);
            }
            _ => panic!("expected samples with synthetic timestamp"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert!(
                    s.iter()
                        .all(|p| p.timestamp_s == 1.0 && p.has_device_timestamp)
                );
            }
            _ => panic!("expected second row samples"),
        }
    }

    #[test]
    fn csv_omitted_trailing_empty_fields_and_empty_rows_are_not_logs() {
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b"time_s,iq,vbus\n2.0,\n,\n1.5,,\n1.5,,24.0\n", 10.0);
        // Only the header log and the final row with a signal sample remain.
        assert_eq!(out.len(), 2, "out={out:?}");
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.starts_with("time_s")));
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "vbus");
                assert!((s[0].value - 24.0).abs() < 1e-12);
            }
            _ => panic!("expected vbus sample and no log lines for sparse rows"),
        }
    }

    #[test]
    fn csv_nonfinite_status_text_and_trailing_empty_cells_preserve_other_channels() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "time_s,iq,vbus,state\n",
            "0,nan,2.0,RUN\n",
            "1,3.0,inf,IDLE\n",
            "2,4.0,5.0,OK,\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert_eq!(out.len(), 4, "out={out:?}");
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "vbus");
                assert_eq!(s[0].value, 2.0);
                assert_eq!(s[0].timestamp_s, 0.0);
            }
            _ => panic!("NaN iq must not discard vbus"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 3.0);
                assert_eq!(s[0].timestamp_s, 1.0);
            }
            _ => panic!("inf vbus must not discard iq"),
        }
        match &out[3] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[1].name, "vbus");
                assert!(s.iter().all(|p| p.timestamp_s == 2.0));
            }
            _ => panic!("trailing empty field must not reject the row"),
        }
    }

    #[test]
    fn csv_unicode_and_space_headers_work_and_logs_never_overwrite_headers() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "time_s, 温度 °C , motor current\n",
            "0,25.5,1.2\n",
            "INFO,boot,ready\n",
            "1,26.0,1.3\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert_eq!(out.len(), 4, "out={out:?}");
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].name, "温度 °C");
                assert_eq!(s[0].value, 25.5);
                assert_eq!(s[1].name, "motor current");
                assert_eq!(s[1].value, 1.2);
            }
            _ => panic!("expected Unicode header samples"),
        }
        assert!(
            matches!(&out[2], TextOutput::Log(l) if l.text == "INFO,boot,ready"),
            "comma log line must remain a log, got {:?}",
            out[2]
        );
        match &out[3] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].name, "温度 °C");
                assert_eq!(s[0].timestamp_s, 1.0);
                assert_eq!(s[1].name, "motor current");
                assert_eq!(s[1].value, 1.3);
            }
            _ => panic!("old header must remain active after a log line"),
        }
        // Explicit reset plus a new header allows a deliberate schema switch
        // even for columns that do not start with a time name.
        dec.reset_csv_headers();
        let switched = dec.feed_bytes(b"a,b\n1,2\n", 11.0);
        assert!(
            matches!(&switched[0], TextOutput::Log(l) if l.text == "a,b"),
            "explicit reset should accept new header"
        );
        assert!(matches!(&switched[1], TextOutput::Samples(s) if s.len() == 2));
    }

    #[test]
    fn csv_header_formula_escape_is_round_tripped() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = "time_s,'=SUM(A1),''=literal,'plain\n0,1,2,3\n";
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert_eq!(out.len(), 2, "out={out:?}");
        match &out[1] {
            TextOutput::Samples(s) => {
                let names: Vec<&str> = s.iter().map(|p| p.name.as_str()).collect();
                assert_eq!(names, vec!["=SUM(A1)", "'=literal", "'plain"]);
            }
            _ => panic!("expected samples after escaped headers"),
        }
        assert_eq!(csv_unescape_header_name("'=1+1"), "=1+1");
        assert_eq!(csv_unescape_header_name("''=1+1"), "'=1+1");
        assert_eq!(csv_unescape_header_name("'plain"), "'plain");
        assert_eq!(csv_unescape_header_name("' =SUM(A1)"), " =SUM(A1)");
        assert_eq!(
            csv_unescape_header_name("'\u{3000}'=SUM(A1)"),
            "\u{3000}'=SUM(A1)"
        );
        assert_eq!(csv_unescape_header_name("'  plain"), "'  plain");
    }

    #[test]
    fn teleplot_official_units_xy_and_textual_flags_are_understood() {
        let mut dec = TextStreamDecoder::new("RTT");
        let stream = concat!(
            ">temperature:1627551892437:25.3§°C\n",
            ">position:1.2:0.8|xy\n",
            ">events:42|log\n",
            ">label:hello|t\n",
            ">noise:1.2:0.8|xy|g\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert_eq!(out.len(), 5, "out={out:?}");
        match &out[0] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "temperature");
                assert!((s[0].timestamp_s - 1_627_551_892.437).abs() < 1e-6);
                assert_eq!(s[0].value, 25.3);
                assert_eq!(s[0].unit.as_deref(), Some("°C"));
                assert!(s[0].has_device_timestamp);
            }
            _ => panic!("official §unit line must remain a numeric sample"),
        }
        for (index, expected_base) in [(1usize, "position"), (4usize, "noise")] {
            match &out[index] {
                TextOutput::Samples(s) => {
                    assert_eq!(s.len(), 2);
                    assert_eq!(s[0].name, format!("{expected_base}.x"));
                    assert_eq!(s[0].value, 1.2);
                    assert_eq!(s[1].name, format!("{expected_base}.y"));
                    assert_eq!(s[1].value, 0.8);
                    assert_eq!(s[0].timestamp_s, s[1].timestamp_s);
                    assert!(s.iter().all(|p| !p.has_device_timestamp));
                }
                _ => panic!("XY line must not be misread as a timestamped scalar"),
            }
        }
        assert!(matches!(&out[2], TextOutput::Log(l) if l.text == ">events:42|log"));
        assert!(matches!(&out[3], TextOutput::Log(l) if l.text == ">label:hello|t"));
    }

    #[test]
    fn timestamp_less_lines_distribute_over_supplied_host_window() {
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b">iq:1\n>iq:2\n>iq:3\n", 10.0, 10.3);
        let timestamps: Vec<f64> = out
            .iter()
            .filter_map(|o| match o {
                TextOutput::Samples(samples) => Some(samples[0].timestamp_s),
                _ => None,
            })
            .collect();
        assert_eq!(timestamps.len(), 3);
        assert!(timestamps.windows(2).all(|w| w[1] > w[0]), "{timestamps:?}");
        assert!((timestamps[0] - 10.1).abs() < 1e-9, "{timestamps:?}");
        assert!((timestamps[1] - 10.2).abs() < 1e-9, "{timestamps:?}");
        assert!((timestamps[2] - 10.3).abs() < 1e-9, "{timestamps:?}");
        // Device timestamps are unaffected by the host window.
        let device = dec.feed_bytes_with_host_window(b">x:100:5\n", 20.0, 21.0);
        match &device[0] {
            TextOutput::Samples(s) => {
                assert!((s[0].timestamp_s - 0.1).abs() < 1e-12);
                assert!(s[0].has_device_timestamp);
            }
            _ => panic!("expected device-timestamped sample"),
        }
        // Zero-length/invalid windows fall back to the finite host bound, and
        // synthetic timestamps are capped there instead of walking past it.
        let fallback = dec.feed_bytes_with_host_window(b">y:1\n>y:2\n", 30.0, 30.0);
        match (&fallback[0], &fallback[1]) {
            (TextOutput::Samples(a), TextOutput::Samples(b)) => {
                assert_eq!(a[0].timestamp_s, 30.0);
                assert_eq!(b[0].timestamp_s, 30.0);
            }
            _ => panic!("expected fallback samples"),
        }
    }

    #[test]
    fn r1_csv_schema_only_switches_via_reset_or_explicit_directive() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "time_s,iq\n",
            "0,1.0\n",
            "# WARN,high temperature\n",
            "1,2.0\n",
            "time_s,status,ready\n",
            "2,3.0\n",
            "3,4.0\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "time_s,iq"));
        assert!(
            matches!(&out[1], TextOutput::Samples(s) if s.len()==1 && s[0].name=="iq" && s[0].value==1.0)
        );
        assert!(
            matches!(&out[2], TextOutput::Log(l) if l.text == "# WARN,high temperature"),
            "ordinary comma log must not replace headers: {out:?}"
        );
        for (idx, value) in [(3usize, 2.0), (5, 3.0), (6, 4.0)] {
            match &out[idx] {
                TextOutput::Samples(s) => {
                    assert_eq!(s.len(), 1);
                    assert_eq!(s[0].name, "iq");
                    assert_eq!(s[0].value, value);
                }
                other => panic!("expected iq sample, got {other:?}"),
            }
        }
        assert!(
            matches!(&out[4], TextOutput::Log(l) if l.text == "time_s,status,ready"),
            "time-looking log row must remain a log while headers are active"
        );

        // Explicit `# columns:` / `# header:` directives are schema switches.
        let switched = dec.feed_bytes(
            b"# columns: time_s,state,ready\n5,RUN,42.5\n6,IDLE,43.5\n",
            11.0,
        );
        assert_eq!(switched.len(), 3, "{switched:?}");
        assert!(matches!(&switched[0], TextOutput::Log(l) if l.text.starts_with("# columns:")));
        match &switched[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "ready");
                assert_eq!(s[0].value, 42.5);
                assert_eq!(s[0].timestamp_s, 5.0);
            }
            other => panic!("expected ready sample after directive, got {other:?}"),
        }
        assert!(
            matches!(&switched[2], TextOutput::Samples(s) if s.len()==1 && s[0].name=="ready" && s[0].value==43.5)
        );

        let again = dec.feed_bytes(b"# HEADER: time_s,a,b\n7,1.5,2.5\n", 12.0);
        assert_eq!(again.len(), 2);
        match &again[1] {
            TextOutput::Samples(s) => {
                assert_eq!(
                    s.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                    vec!["a", "b"]
                );
                assert_eq!(
                    s.iter().map(|p| p.value).collect::<Vec<_>>(),
                    vec![1.5, 2.5]
                );
            }
            other => panic!("expected samples after # HEADER directive, got {other:?}"),
        }

        // The explicit public reset still permits switching to a non-time header.
        dec.reset_csv_headers();
        let reset = dec.feed_bytes(b"a,b\n1,2\n", 13.0);
        assert!(matches!(&reset[0], TextOutput::Log(l) if l.text == "a,b"));
        assert!(matches!(&reset[1], TextOutput::Samples(s) if s.len()==2));
    }

    #[test]
    fn r1_csv_unicode_symbol_header_trailing_empty_and_surplus_nonempty_columns() {
        // ℃ is a Unicode symbol (not a letter), and non-time-first headers may
        // still contain it. Extra surplus nonempty cells must not discard the
        // mapped numeric prefix channels.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(
            "i,温度℃,状态\n0,25.5,OK,RUN,extra\n1,26.5,IDLE,extra,9\n".as_bytes(),
            10.0,
        );
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.starts_with("i,温度℃")));
        match &out[1] {
            TextOutput::Samples(s) => {
                let names: Vec<&str> = s.iter().map(|p| p.name.as_str()).collect();
                assert_eq!(names, vec!["i", "温度℃"]);
                assert_eq!(s[1].value, 25.5);
            }
            other => panic!("expected Unicode header samples, got {other:?}"),
        }

        // A time-first header with a writer's trailing comma has one empty
        // trailing header cell. It is ignored rather than rejecting the header.
        let mut csv = TextStreamDecoder::new("UART");
        let out = csv.feed_bytes(b"time_s,iq,vbus,\n0,1.5,24.0,\n1,2.5,25.0,\n", 1.0);
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.starts_with("time_s,iq,vbus")));
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(
                    s.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                    vec!["iq", "vbus"]
                );
                assert_eq!(s[0].timestamp_s, 0.0);
                assert_eq!(s[0].value, 1.5);
                assert_eq!(s[1].value, 24.0);
            }
            other => panic!("expected samples from header with trailing comma, got {other:?}"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 2);
                assert_eq!(s[0].value, 2.5);
                assert_eq!(s[1].value, 25.0);
            }
            other => panic!("expected second row samples, got {other:?}"),
        }
    }

    #[test]
    fn r1_host_window_interpolates_only_timestampless_samples_and_logs_use_end() {
        let mut dec = TextStreamDecoder::new("UART");
        let bytes = b">iq:1\nnormal log line\n>iq:2\n";
        let out = dec.feed_bytes_with_host_window(bytes, 10.0, 10.3);
        assert_eq!(out.len(), 3, "{out:?}");
        let sample_a = match &out[0] {
            TextOutput::Samples(s) => s[0].timestamp_s,
            other => panic!("expected sample, got {other:?}"),
        };
        let sample_b = match &out[2] {
            TextOutput::Samples(s) => s[0].timestamp_s,
            other => panic!("expected sample, got {other:?}"),
        };
        assert!(sample_a > 10.0 && sample_a < 10.3, "{sample_a}");
        assert!(sample_b > sample_a && sample_b <= 10.3, "{sample_b}");
        // Ordinary logs keep the batch end (the `host_now_s` passed by callers),
        // not a byte-position-interpolated timestamp.
        assert!(
            matches!(&out[1], TextOutput::Log(l) if l.text == "normal log line" && l.timestamp_s == 10.3),
            "got {:?}",
            out[1]
        );

        // Textual Teleplot log flags and CSV headers are ordinary logs too.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b">event:hello|t\ntime_s,iq\n", 20.0, 20.5);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.timestamp_s == 20.5));
        assert!(matches!(&out[1], TextOutput::Log(l) if l.timestamp_s == 20.5));

        // Invalid windows use documented finite-end / finite-start fallbacks.
        let mut dec = TextStreamDecoder::new("UART");
        let end_only = dec.feed_bytes_with_host_window(b"log e\n", f64::NAN, 30.0);
        assert!(matches!(&end_only[0], TextOutput::Log(l) if l.timestamp_s == 30.0));
        let mut dec = TextStreamDecoder::new("UART");
        let start_only = dec.feed_bytes_with_host_window(b"log s\n", 40.0, f64::NAN);
        assert!(matches!(&start_only[0], TextOutput::Log(l) if l.timestamp_s == 40.0));
        let mut dec = TextStreamDecoder::new("UART");
        let zero_window = dec.feed_bytes_with_host_window(b"log z\n", 50.0, 50.0);
        assert!(matches!(&zero_window[0], TextOutput::Log(l) if l.timestamp_s == 50.0));
    }

    #[test]
    fn h4_comma_logs_never_pollute_csv_schema_and_true_headers_still_work() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "[INFO] motor boot,ok\n",
            "INFO,boot,ready\n",
            "# WARN,high temperature\n",
            "# a normal comment, with comma\n",
            "time,123\n",
            "time_s,iq\n",
            "0,1.5\n",
            "123,INFO,boot\n",
            "1,2.5\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        let texts: Vec<Option<&str>> = out
            .iter()
            .map(|o| match o {
                TextOutput::Log(l) => Some(l.text.as_str()),
                TextOutput::Samples(_) => None,
            })
            .collect();
        assert_eq!(
            &texts[..6],
            &[
                Some("[INFO] motor boot,ok"),
                Some("INFO,boot,ready"),
                Some("# WARN,high temperature"),
                Some("# a normal comment, with comma"),
                Some("time,123"),
                Some("time_s,iq"),
            ]
        );
        match &out[6] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 1.5);
                assert_eq!(s[0].timestamp_s, 0.0);
                assert!(s[0].has_device_timestamp);
            }
            other => panic!("expected real time_s,iq row, got {other:?}"),
        }
        assert!(
            matches!(&out[7], TextOutput::Log(l) if l.text == "123,INFO,boot"),
            "a prose log with a numeric time cell must not be swallowed: {:?}",
            out[7]
        );
        match &out[8] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 2.5);
                assert_eq!(s[0].timestamp_s, 1.0);
            }
            other => panic!("expected second iq row, got {other:?}"),
        }

        // A true time-first comment header remains accepted; explicit generic
        // directives and API reset are the safe generic-schema routes.
        let mut comment = TextStreamDecoder::new("UART");
        let out = comment.feed_bytes(b"# time_s,iq\n0,1.0\n", 5.0);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "# time_s,iq"));
        assert!(
            matches!(&out[1], TextOutput::Samples(s) if s[0].name == "iq" && s[0].value == 1.0)
        );

        let mut generic = TextStreamDecoder::new("UART");
        let out = generic.feed_bytes(b"# columns: a,b\n1,2\n", 6.0);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(&out[1], TextOutput::Samples(s) if s.len() == 2));
        let out = generic.feed_bytes(b"# header: time_s,ready\n7,42\n", 7.0);
        assert_eq!(out.len(), 2, "{out:?}");
        match &out[1] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].name, "ready");
                assert_eq!(s[0].value, 42.0);
                assert_eq!(s[0].timestamp_s, 7.0);
            }
            other => panic!("expected explicit generic header sample, got {other:?}"),
        }
        let mut reset = TextStreamDecoder::new("UART");
        reset.reset_csv_headers();
        let out = reset.feed_bytes(b"a,b\n1,2\n", 8.0);
        assert!(matches!(&out[0], TextOutput::Log(_)));
        assert!(matches!(&out[1], TextOutput::Samples(s) if s.len() == 2));
    }

    #[test]
    fn l1_parse_line_single_line_bom_logs_control_headers_and_nonfinite_hosts() {
        // Whole CSV text with embedded newlines is rejected by parse_line and
        // cannot create a schema containing control characters.
        let mut dec = TextStreamDecoder::new("UART");
        assert!(dec.parse_line("time_s,iq\n0,1\n", 1.0).is_none());
        let out = dec.feed_bytes(b"time_s,iq\n0,1\n", 2.0);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "time_s,iq"));
        assert!(matches!(&out[1], TextOutput::Samples(s) if s[0].name == "iq"));

        // Embedded CR and other control characters in a header are rejected.
        for bad_header in [
            "time_s,iq\x07\n",
            "time_s,i\x01q\n",
            "time_s,iq\rjunk\n",
            "time_s,\u{0001}iq\n",
        ] {
            let mut dec = TextStreamDecoder::new("UART");
            let out = dec.feed_bytes(bad_header.as_bytes(), 3.0);
            assert!(
                !out.iter().any(|o| matches!(o, TextOutput::Samples(_))),
                "{bad_header:?}"
            );
            let data = dec.feed_bytes(b"0,1.0\n", 4.0);
            assert!(
                matches!(&data[0], TextOutput::Log(_)),
                "{bad_header:?}: no pseudo-schema may be installed"
            );
            // A following valid time-first header still establishes the schema.
            let good = dec.feed_bytes(b"time_s,iq\n0,1.0\n", 5.0);
            assert_eq!(good.len(), 2, "{bad_header:?}: {good:?}");
        }

        // BOM is removed before trimming so whitespace after it does not hide
        // a valid Teleplot prefix.
        let mut dec = TextStreamDecoder::new("UART");
        match dec.parse_line("\u{feff} >iq:1.25", 6.0) {
            Some(TextOutput::Samples(s)) => {
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 1.25);
            }
            other => panic!("expected BOM+space Teleplot sample, got {other:?}"),
        }
        let mut bom_csv = TextStreamDecoder::new("UART");
        let out = bom_csv.feed_bytes("\u{feff} time_s,iq\n0,1.0\n".as_bytes(), 6.5);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(
            matches!(&out[1], TextOutput::Samples(s) if s[0].name == "iq" && s[0].value == 1.0)
        );

        // Ordinary logs keep leading/trailing whitespace unmodified.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b"  hello, world  \n\tlog tail \n", 7.0);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "  hello, world  "));
        assert!(matches!(&out[1], TextOutput::Log(l) if l.text == "\tlog tail "));

        // Non-finite host bounds fall back to a finite timestamp; logs never
        // carry NaN/Inf into the terminal timeline.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b"log nan\n>iq:1\n>iq:2\n", f64::NAN, f64::NAN);
        for item in &out {
            let ts = match item {
                TextOutput::Log(l) => l.timestamp_s,
                TextOutput::Samples(s) => s[0].timestamp_s,
            };
            assert!(ts.is_finite(), "non-finite timestamp: {item:?}");
        }
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes(b"direct nan log\n>iq:3\n", f64::NAN);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.timestamp_s.is_finite()));
        match &out[1] {
            TextOutput::Samples(s) => assert!(s[0].timestamp_s.is_finite()),
            other => panic!("expected finite synthetic sample, got {other:?}"),
        }
    }

    #[test]
    fn l1_synthetic_timestamps_are_capped_at_host_window_end() {
        // Zero and reversed windows fall back to the finite host bound but may
        // not walk beyond it by +1 us per timestampless line.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b">iq:1\n>iq:2\n>iq:3\nlog e\n", 30.0, 30.0);
        let ts: Vec<f64> = out
            .iter()
            .map(|o| match o {
                TextOutput::Samples(s) => s[0].timestamp_s,
                TextOutput::Log(l) => l.timestamp_s,
            })
            .collect();
        assert!(ts.iter().all(|t| *t <= 30.0 && t.is_finite()), "{ts:?}");
        assert!(ts.windows(2).all(|w| w[1] >= w[0]), "{ts:?}");

        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b">iq:1\n>iq:2\nlog r\n", 40.0, 39.0);
        for o in &out {
            let t = match o {
                TextOutput::Samples(s) => s[0].timestamp_s,
                TextOutput::Log(l) => l.timestamp_s,
            };
            assert!(t <= 39.0 && t.is_finite(), "{o:?}");
        }

        // A large burst in a valid host window interpolates within the window
        // and never exceeds its end even when 1 us stepping would do so.
        let mut dec = TextStreamDecoder::new("UART");
        let mut stream = String::new();
        for _ in 0..500 {
            stream.push_str(">v:1\n");
        }
        let out = dec.feed_bytes_with_host_window(stream.as_bytes(), 100.0, 100.000_01);
        assert_eq!(out.len(), 500);
        for o in &out {
            let TextOutput::Samples(s) = o else {
                panic!("expected sample")
            };
            assert!(
                s[0].timestamp_s >= 100.0 && s[0].timestamp_s <= 100.000_01,
                "timestamp outside window: {}",
                s[0].timestamp_s
            );
        }

        // Timestamp-less CSV rows share the same cap.
        let mut dec = TextStreamDecoder::new("UART");
        let out = dec.feed_bytes_with_host_window(b"time_s,iq\n,1.0\n,2.0\n", 0.0, 0.0);
        for o in &out {
            match o {
                TextOutput::Samples(s) => {
                    assert!(s[0].timestamp_s <= 0.0 && s[0].timestamp_s.is_finite());
                }
                TextOutput::Log(l) => assert_eq!(l.timestamp_s, 0.0),
            }
        }
    }

    #[test]
    fn r3_m5_implicit_generic_headers_reject_colon_log_prefixes_and_keep_time_csv() {
        let mut dec = TextStreamDecoder::new("UART");
        let stream = concat!(
            "INFO:boot,ready\n",
            "WARN:motor,overheat\n",
            "ERROR:timeout,retrying\n",
            "time_s,iq\n",
            "0.1,1.5\n",
            "0.2,2.5\n",
        );
        let out = dec.feed_bytes(stream.as_bytes(), 10.0);
        assert_eq!(out.len(), 6, "{out:?}");
        for (idx, expected) in [
            "INFO:boot,ready",
            "WARN:motor,overheat",
            "ERROR:timeout,retrying",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                matches!(&out[idx], TextOutput::Log(l) if l.text == expected),
                "log line {expected:?} must not establish a schema: {:?}",
                out[idx]
            );
        }
        assert!(matches!(&out[3], TextOutput::Log(l) if l.text == "time_s,iq"));
        match &out[4] {
            TextOutput::Samples(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 1.5);
                assert_eq!(s[0].timestamp_s, 0.1);
                assert!(s[0].has_device_timestamp);
            }
            other => panic!("expected real time_s,iq sample, got {other:?}"),
        }
        match &out[5] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 2.5);
                assert_eq!(s[0].timestamp_s, 0.2);
            }
            other => panic!("expected second real iq sample, got {other:?}"),
        }

        // Plain identifier-like legacy headers remain implicitly accepted,
        // including Unicode unit/state names.
        let mut plain = TextStreamDecoder::new("UART");
        let out = plain.feed_bytes(b"iq,id\n0.1,2.5\n", 1.0);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text == "iq,id"));
        match &out[1] {
            TextOutput::Samples(s) => {
                let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
                assert_eq!(names, vec!["iq", "id"]);
                assert_eq!(s[0].value, 0.1);
                assert_eq!(s[1].value, 2.5);
                assert!(!s[0].has_device_timestamp);
            }
            other => panic!("expected generic sample, got {other:?}"),
        }
        let mut unicode = TextStreamDecoder::new("UART");
        let out = unicode.feed_bytes("i,温度℃,状态\n1,25.5,RUN\n".as_bytes(), 2.0);
        assert!(
            matches!(&out[0], TextOutput::Log(l) if l.text == "i,温度℃,状态"),
            "{out:?}"
        );
        match &out[1] {
            TextOutput::Samples(s) => {
                let names: Vec<&str> = s.iter().map(|x| x.name.as_str()).collect();
                assert_eq!(names, vec!["i", "温度℃"]);
                assert_eq!(s[0].value, 1.0);
                assert_eq!(s[1].value, 25.5);
            }
            other => panic!("expected Unicode generic sample, got {other:?}"),
        }
        // Simple all-identifier English prose (`motor,ok`) is inherently
        // ambiguous and remains implicitly accepted; explicit directives are
        // the unambiguous route for schema declarations.
        let mut ambiguous = TextStreamDecoder::new("UART");
        let out = ambiguous.feed_bytes(b"# columns: motor,ok\n3,4\n", 3.0);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(&out[1], TextOutput::Samples(s) if s.len() == 2));
    }

    #[test]
    fn r3_l1_direct_parse_line_sanitizes_nonfinite_host_timestamps() {
        let mut dec = TextStreamDecoder::new("UART");
        match dec.parse_line(">iq:1.0", 10.0) {
            Some(TextOutput::Samples(s)) => assert_eq!(s[0].timestamp_s, 10.0),
            other => panic!("expected initial synthetic sample, got {other:?}"),
        }
        for host in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let out = dec.parse_line("log nan host", host).expect("log");
            match out {
                TextOutput::Log(l) => {
                    assert!(
                        l.timestamp_s >= 10.0,
                        "fallback must come from the last synthetic watermark, got {}",
                        l.timestamp_s
                    );
                    assert!(l.timestamp_s.is_finite());
                }
                other => panic!("expected log, got {other:?}"),
            }
            let out = dec.parse_line(">iq:2.0", host).expect("sample");
            match out {
                TextOutput::Samples(s) => {
                    assert!(s[0].timestamp_s.is_finite());
                    assert!(s[0].timestamp_s > 10.0);
                }
                other => panic!("expected sample, got {other:?}"),
            }
        }

        // Fresh decoder with no synthetic watermark falls back to 0.0.
        let mut fresh = TextStreamDecoder::new("UART");
        match fresh.parse_line("log fresh", f64::NAN) {
            Some(TextOutput::Log(l)) => assert_eq!(l.timestamp_s, 0.0),
            other => panic!("expected fresh log, got {other:?}"),
        }
        match fresh.parse_line(">v:1.0", f64::INFINITY) {
            Some(TextOutput::Samples(s)) => {
                assert_eq!(s[0].timestamp_s, 0.0);
                assert!(s[0].timestamp_s.is_finite());
            }
            other => panic!("expected fresh sample, got {other:?}"),
        }

        // Timestamp-less CSV through direct parse_line also stays finite.
        let mut csv = TextStreamDecoder::new("UART");
        assert!(matches!(
            csv.parse_line("time_s,iq", f64::NAN),
            Some(TextOutput::Log(_))
        ));
        match csv.parse_line(",1.5", f64::INFINITY) {
            Some(TextOutput::Samples(s)) => {
                assert_eq!(s[0].name, "iq");
                assert_eq!(s[0].value, 1.5);
                assert!(s[0].timestamp_s.is_finite());
            }
            other => panic!("expected CSV sample, got {other:?}"),
        }
    }

    #[test]
    fn r3_discard_partial_line_preserves_synthetic_watermark_and_csv_schema() {
        let mut dec = TextStreamDecoder::new("UART");
        let first = dec.feed_bytes(b">iq:1.0\npartial", 5.0);
        let first_ts = match &first[0] {
            TextOutput::Samples(s) => s[0].timestamp_s,
            other => panic!("expected sample, got {other:?}"),
        };
        assert_eq!(first_ts, 5.0);
        dec.discard_partial_line();
        let second = dec.feed_bytes(b">iq:2.0\n", 5.0);
        match &second[0] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].value, 2.0);
                assert!(
                    s[0].timestamp_s > first_ts,
                    "synthetic watermark must survive discard_partial_line"
                );
                assert_eq!(s[0].timestamp_s, first_ts + 1e-6);
            }
            other => panic!("expected sample after discard, got {other:?}"),
        }

        // Overlong-line discard mode is also cleared so the next line parses.
        let mut long = TextStreamDecoder::new("UART");
        let noisy = vec![b'a'; MAX_TEXT_LINE_BUF_BYTES + 32];
        let out = long.feed_bytes(&noisy, 1.0);
        assert!(matches!(&out[0], TextOutput::Log(l) if l.text.contains("Discarded")));
        assert!(long.discarding_long_line);
        long.discard_partial_line();
        assert!(!long.discarding_long_line);
        assert!(long.line_buf.is_empty());
        let recovered = long.feed_bytes(b"ok\n", 2.0);
        assert!(matches!(&recovered[0], TextOutput::Log(l) if l.text == "ok"));

        // Active CSV schema survives a partial line discard.
        let mut csv = TextStreamDecoder::new("UART");
        let out = csv.feed_bytes(b"time_s,iq\n0.5,7.5\n0.6,8.5\n", 0.0);
        assert_eq!(out.len(), 3, "{out:?}");
        let _ = csv.feed_bytes(b"0.7,par", 0.0);
        csv.discard_partial_line();
        let out = csv.feed_bytes(b"tial\n0.8,9.5\n", 0.0);
        let samples: Vec<&TextSample> = out
            .iter()
            .filter_map(|o| match o {
                TextOutput::Samples(s) => Some(&s[0]),
                _ => None,
            })
            .collect();
        assert_eq!(
            samples.len(),
            1,
            "partial old line must not poison next row"
        );
        assert_eq!(samples[0].name, "iq");
        assert_eq!(samples[0].value, 9.5);
        assert_eq!(samples[0].timestamp_s, 0.8);
    }
}
