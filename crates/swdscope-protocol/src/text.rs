use swdscope_core::TerminalLine;

/// A single waveform data point parsed from a zero-config text stream (Teleplot or CSV).
#[derive(Debug, Clone, PartialEq)]
pub struct TextSample {
    pub name: String,
    pub timestamp_s: f64,
    pub value: f64,
    pub unit: Option<String>,
}

/// Output item emitted by `TextStreamDecoder`.
#[derive(Debug, Clone)]
pub enum TextOutput {
    Samples(Vec<TextSample>),
    Log(TerminalLine),
}

/// Tier 1 zero-config text stream parser.
///
/// Automatically separates:
/// - **Teleplot lines**: `>iq:1.24`, `>iq:12345:1.24`, `>vbus:24.1|V`
/// - **Headered CSV lines**: `t,iq,id` followed by `0.001,1.2,0.03`
/// - **Normal firmware logs**: forwarded unmodified to the terminal panel.
pub struct TextStreamDecoder {
    source_name: String,
    line_buf: String,
    csv_headers: Option<Vec<String>>,
}

const MAX_TEXT_LINE_BUF_BYTES: usize = 16 * 1024;

impl TextStreamDecoder {
    pub fn new(source_name: impl Into<String>) -> Self {
        Self {
            source_name: source_name.into(),
            line_buf: String::new(),
            csv_headers: None,
        }
    }

    /// Feeds raw bytes (from RTT Channel 0 or UART) and emits parsed telemetry and/or log lines.
    pub fn feed_bytes(&mut self, bytes: &[u8], host_now_s: f64) -> Vec<TextOutput> {
        let mut out = Vec::new();
        let chunk = String::from_utf8_lossy(bytes);
        self.line_buf.push_str(&chunk);

        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].trim_end_matches('\r').to_string();
            self.line_buf.drain(..=nl);
            if line.is_empty() {
                continue;
            }
            if let Some(item) = self.parse_line(&line, host_now_s) {
                out.push(item);
            }
        }
        // Prevent unbounded OOM growth if noisy/binary UART data arrives without newlines.
        if self.line_buf.len() > MAX_TEXT_LINE_BUF_BYTES {
            self.line_buf.clear();
            out.push(TextOutput::Log(TerminalLine {
                timestamp_s: host_now_s,
                source: self.source_name.clone(),
                text: "[WARN] Discarded >16KB unterminated text stream (check baudrate or load protocol.yaml)".into(),
            }));
        }
        out
    }

    pub fn parse_line(&mut self, line: &str, host_now_s: f64) -> Option<TextOutput> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }

        // 1. Teleplot syntax: `>name:value`, `>name:ts_ms:value`, `>name:value|unit`
        if let Some(rest) = trimmed.strip_prefix('>')
            && let Some(sample) = parse_teleplot_body(rest, host_now_s)
        {
            return Some(TextOutput::Samples(vec![sample]));
        }

        // 2. CSV header auto-detection (e.g. `time,iq,id` or `# time,iq,id`)
        let csv_candidate = trimmed.strip_prefix('#').map(str::trim).unwrap_or(trimmed);
        if csv_candidate.contains(',') {
            let cols: Vec<&str> = csv_candidate.split(',').map(str::trim).collect();
            if cols.len() >= 2 {
                // If all columns parse as finite f64 and we already have headers -> CSV data row!
                let numeric_vals: Option<Vec<f64>> = cols
                    .iter()
                    .map(|c| c.parse::<f64>().ok().filter(|v| v.is_finite()))
                    .collect();

                if let Some(vals) = numeric_vals {
                    if let Some(headers) = &self.csv_headers
                        && headers.len() == vals.len()
                    {
                        let mut samples = Vec::new();
                        let has_time_col = is_time_header(&headers[0]);
                        let ts = if has_time_col { vals[0] } else { host_now_s };
                        let start_idx = usize::from(has_time_col);
                        for i in start_idx..vals.len() {
                            samples.push(TextSample {
                                name: headers[i].clone(),
                                timestamp_s: ts,
                                value: vals[i],
                                unit: None,
                            });
                        }
                        if !samples.is_empty() {
                            return Some(TextOutput::Samples(samples));
                        }
                    }
                } else if cols.iter().all(|c| is_valid_csv_ident(c)) {
                    // Valid header line! Save headers and also show it in logs for visibility.
                    self.csv_headers = Some(cols.iter().map(|s| (*s).to_string()).collect());
                    return Some(TextOutput::Log(TerminalLine {
                        timestamp_s: host_now_s,
                        source: self.source_name.clone(),
                        text: trimmed.to_string(),
                    }));
                }
            }
        }

        // 3. Regular log line
        Some(TextOutput::Log(TerminalLine {
            timestamp_s: host_now_s,
            source: self.source_name.clone(),
            text: trimmed.to_string(),
        }))
    }
}

fn parse_teleplot_body(body: &str, host_now_s: f64) -> Option<TextSample> {
    // Strip optional Teleplot trailing flags/unit after `|` (e.g. `|g` or `|A`)
    let (main_part, unit) = match body.split_once('|') {
        Some((m, u)) => {
            let u_clean = u.trim();
            let unit = if u_clean.is_empty() || u_clean == "g" || u_clean == "xy" {
                None
            } else {
                Some(u_clean.to_string())
            };
            (m.trim(), unit)
        }
        None => (body.trim(), None),
    };

    let mut parts = main_part.split(':');
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let second = parts.next()?.trim();
    if let Some(third) = parts.next() {
        // `>name:timestamp_ms:value` (Teleplot wire spec uses milliseconds consistently)
        let ts_ms: f64 = second.parse().ok()?;
        let val: f64 = third.trim().parse().ok()?;
        if !ts_ms.is_finite() || !val.is_finite() {
            return None;
        }
        let ts_s = ts_ms * 0.001;
        Some(TextSample {
            name: name.to_string(),
            timestamp_s: ts_s,
            value: val,
            unit,
        })
    } else {
        // `>name:value`
        let val: f64 = second.parse().ok()?;
        if !val.is_finite() {
            return None;
        }
        Some(TextSample {
            name: name.to_string(),
            timestamp_s: host_now_s,
            value: val,
            unit,
        })
    }
}

fn is_valid_csv_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '[' | ']'))
}

fn is_time_header(h: &str) -> bool {
    let lower = h.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "t" | "time" | "time_s" | "ts" | "timestamp" | "timestamp_s"
    )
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
            }
            _ => panic!("expected teleplot sample"),
        }
        match &out[2] {
            TextOutput::Samples(s) => {
                assert_eq!(s[0].name, "id");
                assert!((s[0].timestamp_s - 2.5).abs() < 1e-6);
                assert!((s[0].value - (-0.04)).abs() < 1e-6);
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
                assert_eq!(s[0].name, "iq");
                assert!((s[0].timestamp_s - 0.010).abs() < 1e-6);
                assert!((s[0].value - 2.5).abs() < 1e-6);
                assert_eq!(s[1].name, "vbus");
                assert!((s[1].value - 24.1).abs() < 1e-6);
            }
            _ => panic!("expected csv samples"),
        }
    }
}
