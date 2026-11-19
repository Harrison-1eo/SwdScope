use std::collections::BTreeMap;
use std::path::Path;

use prost::Message;
use swdscope_core::{Result, TraceEvent, TraceEventKind};

/// Official Perfetto `perfetto.protos.Trace` wire representation.
#[derive(Clone, PartialEq, Message)]
pub struct PerfettoTrace {
    #[prost(message, repeated, tag = "1")]
    pub packet: Vec<TracePacket>,
}

/// Official Perfetto `perfetto.protos.TracePacket` wire representation.
#[derive(Clone, PartialEq, Message)]
pub struct TracePacket {
    #[prost(uint64, optional, tag = "8")]
    pub timestamp: Option<u64>,
    #[prost(uint32, optional, tag = "10")]
    pub trusted_packet_sequence_id: Option<u32>,
    #[prost(message, optional, tag = "11")]
    pub track_event: Option<TrackEvent>,
    #[prost(uint32, optional, tag = "13")]
    pub sequence_flags: Option<u32>,
    #[prost(message, optional, tag = "60")]
    pub track_descriptor: Option<TrackDescriptor>,
}

/// Official Perfetto `perfetto.protos.TrackDescriptor`.
#[derive(Clone, PartialEq, Message)]
pub struct TrackDescriptor {
    #[prost(uint64, optional, tag = "1")]
    pub uuid: Option<u64>,
    #[prost(string, optional, tag = "2")]
    pub name: Option<String>,
    #[prost(uint64, optional, tag = "5")]
    pub parent_uuid: Option<u64>,
    #[prost(message, optional, tag = "8")]
    pub counter: Option<CounterDescriptor>,
}

/// Official Perfetto `perfetto.protos.CounterDescriptor`.
#[derive(Clone, PartialEq, Message)]
pub struct CounterDescriptor {
    #[prost(string, optional, tag = "6")]
    pub unit_name: Option<String>,
}

/// Official Perfetto `perfetto.protos.TrackEvent`.
#[derive(Clone, PartialEq, Message)]
pub struct TrackEvent {
    #[prost(int32, optional, tag = "9")]
    pub r#type: Option<i32>,
    #[prost(uint64, optional, tag = "11")]
    pub track_uuid: Option<u64>,
    #[prost(string, repeated, tag = "22")]
    pub categories: Vec<String>,
    #[prost(string, optional, tag = "23")]
    pub name: Option<String>,
    #[prost(double, optional, tag = "44")]
    pub double_counter_value: Option<f64>,
}

const TRUSTED_SEQ_ID: u32 = 1;
const ROOT_TRACK_UUID: u64 = 0x5357_4453_0000_0001; // "SWDS" root process track

/// Encodes `TraceEvent` records into a valid Google Perfetto `.pftrace` binary protobuf payload.
pub fn encode_pftrace(events: &[TraceEvent]) -> Vec<u8> {
    let mut packets: Vec<TracePacket> = Vec::with_capacity(events.len() + 16);

    // 1. Emit root container track descriptor ("SwdScope MCU Trace")
    packets.push(TracePacket {
        timestamp: None,
        trusted_packet_sequence_id: Some(TRUSTED_SEQ_ID),
        track_event: None,
        sequence_flags: Some(1), // SEQ_INCREMENTAL_STATE_CLEARED
        track_descriptor: Some(TrackDescriptor {
            uuid: Some(ROOT_TRACK_UUID),
            name: Some("SwdScope Target MCU".into()),
            parent_uuid: None,
            counter: None,
        }),
    });

    // 2. Discover unique tracks and emit a TrackDescriptor for each
    let mut tracks: BTreeMap<u64, (String, bool)> = BTreeMap::new();
    for ev in events {
        let is_counter = ev.kind == TraceEventKind::Counter;
        tracks
            .entry(ev.track_id)
            .or_insert_with(|| (ev.track_name.clone(), is_counter));
    }

    for (track_id, (track_name, is_counter)) in tracks {
        let uuid = track_uuid(track_id);
        packets.push(TracePacket {
            timestamp: None,
            trusted_packet_sequence_id: Some(TRUSTED_SEQ_ID),
            track_event: None,
            sequence_flags: None,
            track_descriptor: Some(TrackDescriptor {
                uuid: Some(uuid),
                name: Some(track_name),
                parent_uuid: Some(ROOT_TRACK_UUID),
                counter: if is_counter {
                    Some(CounterDescriptor {
                        unit_name: Some("val".into()),
                    })
                } else {
                    None
                },
            }),
        });
    }

    // 3. Emit sorted TrackEvent packets
    let mut sorted: Vec<&TraceEvent> = events.iter().collect();
    sorted.sort_by_key(|e| e.timestamp_ns);

    for ev in sorted {
        let event_type = match ev.kind {
            TraceEventKind::SliceBegin => 1,
            TraceEventKind::SliceEnd => 2,
            TraceEventKind::Instant => 3,
            TraceEventKind::Counter => 4,
        };
        let is_end = ev.kind == TraceEventKind::SliceEnd;
        let is_counter = ev.kind == TraceEventKind::Counter;
        packets.push(TracePacket {
            timestamp: Some(ev.timestamp_ns),
            trusted_packet_sequence_id: Some(TRUSTED_SEQ_ID),
            track_event: Some(TrackEvent {
                r#type: Some(event_type),
                track_uuid: Some(track_uuid(ev.track_id)),
                categories: if is_end || is_counter {
                    Vec::new()
                } else {
                    vec!["rtos".into()]
                },
                name: if is_end || is_counter {
                    None
                } else {
                    Some(ev.name.clone())
                },
                double_counter_value: if is_counter {
                    Some(ev.value.unwrap_or(0.0))
                } else {
                    None
                },
            }),
            sequence_flags: None,
            track_descriptor: None,
        });
    }

    let trace = PerfettoTrace { packet: packets };
    trace.encode_to_vec()
}

fn track_uuid(track_id: u64) -> u64 {
    ROOT_TRACK_UUID.wrapping_add(1000).wrapping_add(track_id)
}

/// Writes a `.pftrace` file to disk.
pub fn write_pftrace_file(events: &[TraceEvent], path: &Path) -> Result<usize> {
    let bytes = encode_pftrace(events);
    std::fs::write(path, &bytes)?;
    Ok(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_valid_perfetto_protobuf_trace() {
        let events = vec![
            TraceEvent {
                timestamp_ns: 1_000_000,
                track_id: 1,
                track_name: "PWM_FOC_ISR".into(),
                name: "FOC_Step".into(),
                kind: TraceEventKind::SliceBegin,
                value: None,
            },
            TraceEvent {
                timestamp_ns: 1_018_000,
                track_id: 1,
                track_name: "PWM_FOC_ISR".into(),
                name: "FOC_Step".into(),
                kind: TraceEventKind::SliceEnd,
                value: None,
            },
            TraceEvent {
                timestamp_ns: 1_010_000,
                track_id: 100,
                track_name: "i_q".into(),
                name: "i_q".into(),
                kind: TraceEventKind::Counter,
                value: Some(3.45),
            },
        ];

        let bytes = encode_pftrace(&events);
        assert!(!bytes.is_empty());
        let decoded = PerfettoTrace::decode(bytes.as_slice()).expect("valid protobuf");
        // 1 root track + 2 child tracks + 3 event packets = 6 packets
        assert_eq!(decoded.packet.len(), 6);
        assert_eq!(
            decoded.packet[0]
                .track_descriptor
                .as_ref()
                .unwrap()
                .name
                .as_deref(),
            Some("SwdScope Target MCU")
        );
        // Events should be sorted by timestamp (1_000_000, 1_010_000, 1_018_000)
        assert_eq!(decoded.packet[3].timestamp, Some(1_000_000));
        assert_eq!(decoded.packet[4].timestamp, Some(1_010_000));
        assert_eq!(decoded.packet[5].timestamp, Some(1_018_000));
        assert_eq!(
            decoded.packet[4]
                .track_event
                .as_ref()
                .unwrap()
                .double_counter_value,
            Some(3.45)
        );
    }
}
