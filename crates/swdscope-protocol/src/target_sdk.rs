use swdscope_core::{TraceEvent, TraceEventKind};

use crate::crc::crc16_ccitt;

const MAGIC: [u8; 2] = [0x53, 0x57]; // 'S', 'W'
const PKT_SAMPLES: u8 = 0x01;
const PKT_TRACE: u8 = 0x02;

/// Packet decoded from Tier 3 `target-sdk/c/swdscope_target.h` binary RTT stream.
#[derive(Debug, Clone)]
pub enum TargetSdkPacket {
    Samples {
        seq: u16,
        timestamp_us: u64,
        values: Vec<f32>,
    },
    Trace(TraceEvent),
}

/// Stateful streaming decoder matching `target-sdk/c/swdscope_target.h`.
#[derive(Debug, Default)]
pub struct TargetSdkDecoder {
    buf: Vec<u8>,
    last_seq: Option<u16>,
    last_ts_u32: Option<u32>,
    ts_wrap_epoch: u64,
    pub packets_ok: u64,
    pub crc_errors: u64,
    pub seq_drops: u64,
}

impl TargetSdkDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn unwrap_ts_us(&mut self, ts_u32: u32) -> u64 {
        if let Some(prev) = self.last_ts_u32
            && prev >= 0x8000_0000
            && ts_u32 < 0x4000_0000
        {
            self.ts_wrap_epoch = self.ts_wrap_epoch.wrapping_add(1);
        }
        self.last_ts_u32 = Some(ts_u32);
        (self.ts_wrap_epoch << 32) | (ts_u32 as u64)
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<TargetSdkPacket> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0usize;

        loop {
            let Some(pos) = self.buf[start..].windows(2).position(|w| w == MAGIC) else {
                if self.buf.len().saturating_sub(start) > 1 {
                    start = self.buf.len() - 1;
                }
                break;
            };
            if pos > 0 {
                start += pos;
            }
            if self.buf.len().saturating_sub(start) < 4 {
                break;
            }
            let pkt_type = self.buf[start + 2];
            match pkt_type {
                PKT_SAMPLES => {
                    let count = self.buf[start + 3] as usize;
                    if count == 0 || count > 8 {
                        start += 1;
                        continue;
                    }
                    let total_len = 12 + count * 4;
                    if self.buf.len().saturating_sub(start) < total_len {
                        break;
                    }
                    let frame = self.buf[start..start + total_len].to_vec();
                    let crc_calc = crc16_ccitt(&frame[2..total_len - 2]);
                    let crc_wire = u16::from_le_bytes([frame[total_len - 2], frame[total_len - 1]]);
                    if crc_calc != crc_wire {
                        self.crc_errors += 1;
                        start += 1;
                        continue;
                    }
                    let seq = u16::from_le_bytes([frame[4], frame[5]]);
                    let ts_us_raw = u32::from_le_bytes([frame[6], frame[7], frame[8], frame[9]]);
                    let ts_us = self.unwrap_ts_us(ts_us_raw);
                    if let Some(prev) = self.last_seq {
                        let expected = prev.wrapping_add(1);
                        if seq != expected {
                            let gap = seq.wrapping_sub(expected);
                            // Only treat small forward gaps as drops; duplicates, reordering
                            // and device restarts must not add ~65535 phantom drops.
                            if gap > 0 && gap < 0x8000 {
                                self.seq_drops += gap as u64;
                            }
                        }
                    }
                    self.last_seq = Some(seq);

                    let mut values = Vec::with_capacity(count);
                    for i in 0..count {
                        let off = 10 + i * 4;
                        values.push(f32::from_le_bytes([
                            frame[off],
                            frame[off + 1],
                            frame[off + 2],
                            frame[off + 3],
                        ]));
                    }
                    start += total_len;
                    self.packets_ok += 1;
                    out.push(TargetSdkPacket::Samples {
                        seq,
                        timestamp_us: ts_us,
                        values,
                    });
                }
                PKT_TRACE => {
                    const TRACE_LEN: usize = 16;
                    if self.buf.len().saturating_sub(start) < TRACE_LEN {
                        break;
                    }
                    let frame = self.buf[start..start + TRACE_LEN].to_vec();
                    let crc_calc = crc16_ccitt(&frame[2..14]);
                    let crc_wire = u16::from_le_bytes([frame[14], frame[15]]);
                    if crc_calc != crc_wire {
                        self.crc_errors += 1;
                        start += 1;
                        continue;
                    }
                    let kind = match frame[3] {
                        1 => TraceEventKind::SliceBegin,
                        2 => TraceEventKind::SliceEnd,
                        3 => TraceEventKind::Instant,
                        4 => TraceEventKind::Counter,
                        _ => {
                            start += 1;
                            continue;
                        }
                    };
                    let track_id = u16::from_le_bytes([frame[4], frame[5]]) as u64;
                    let ts_us_raw = u32::from_le_bytes([frame[6], frame[7], frame[8], frame[9]]);
                    let ts_us = self.unwrap_ts_us(ts_us_raw);
                    let val = f32::from_le_bytes([frame[10], frame[11], frame[12], frame[13]]);
                    start += TRACE_LEN;
                    self.packets_ok += 1;
                    out.push(TargetSdkPacket::Trace(TraceEvent {
                        timestamp_ns: ts_us.saturating_mul(1000),
                        track_id,
                        track_name: format!("Track_{track_id}"),
                        name: format!("Event_{track_id}"),
                        kind,
                        value: (kind == TraceEventKind::Counter).then_some(val as f64),
                    }));
                }
                _ => {
                    start += 1;
                }
            }
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_c_sdk_sample_and_trace_packets() {
        // Construct exact binary packets matching swdscope_target.h
        let mut pkt = vec![0x53u8, 0x57, 0x01, 2];
        pkt.extend_from_slice(&0u16.to_le_bytes()); // seq = 0
        pkt.extend_from_slice(&12345u32.to_le_bytes()); // ts_us
        pkt.extend_from_slice(&1.5f32.to_le_bytes());
        pkt.extend_from_slice(&(-0.25f32).to_le_bytes());
        let crc = crc16_ccitt(&pkt[2..]);
        pkt.extend_from_slice(&crc.to_le_bytes());

        let mut trace_pkt = vec![0x53u8, 0x57, 0x02, 1]; // SliceBegin
        trace_pkt.extend_from_slice(&7u16.to_le_bytes());
        trace_pkt.extend_from_slice(&12350u32.to_le_bytes());
        trace_pkt.extend_from_slice(&0.0f32.to_le_bytes());
        let tcrc = crc16_ccitt(&trace_pkt[2..]);
        trace_pkt.extend_from_slice(&tcrc.to_le_bytes());

        let mut stream = vec![0xFF, 0x00]; // leading junk
        stream.extend_from_slice(&pkt);
        stream.extend_from_slice(&trace_pkt);

        let mut dec = TargetSdkDecoder::new();
        let res = dec.feed_bytes(&stream);
        assert_eq!(res.len(), 2);
        match &res[0] {
            TargetSdkPacket::Samples {
                seq,
                timestamp_us,
                values,
            } => {
                assert_eq!(*seq, 0);
                assert_eq!(*timestamp_us, 12345);
                assert_eq!(values, &[1.5, -0.25]);
            }
            _ => panic!("expected samples packet"),
        }
        match &res[1] {
            TargetSdkPacket::Trace(ev) => {
                assert_eq!(ev.track_id, 7);
                assert_eq!(ev.timestamp_ns, 12_350_000);
                assert_eq!(ev.kind, TraceEventKind::SliceBegin);
            }
            _ => panic!("expected trace packet"),
        }
    }
}
