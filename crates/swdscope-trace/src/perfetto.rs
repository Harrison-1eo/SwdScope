use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Identity of one Perfetto track within a trace.
///
/// Slice/instant events are grouped by logical track id. Counters additionally
/// carry their signal name (`TraceEvent::name`) so multiple counters sharing a
/// numeric track id do not collapse into one plotted series.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TrackKey {
    Slice(u64),
    Counter {
        track_id: u64,
        track_name: String,
        name: String,
    },
}

fn track_key(ev: &TraceEvent) -> TrackKey {
    if ev.kind == TraceEventKind::Counter {
        TrackKey::Counter {
            track_id: ev.track_id,
            track_name: ev.track_name.clone(),
            name: ev.name.clone(),
        }
    } else {
        TrackKey::Slice(ev.track_id)
    }
}

fn counter_display_name(track_id: u64, track_name: &str, event_name: &str) -> String {
    let track_name = track_name.trim();
    let event_name = event_name.trim();
    match (track_name.is_empty(), event_name.is_empty()) {
        (true, true) => format!("Counter {track_id}"),
        (true, false) => event_name.to_owned(),
        (false, true) => track_name.to_owned(),
        (false, false) if track_name == event_name => track_name.to_owned(),
        (false, false) => format!("{track_name} / {event_name}"),
    }
}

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

    // 2. Discover unique tracks and emit a TrackDescriptor for each.
    // Counter and non-counter events sharing the same `track_id` are distinct
    // Perfetto tracks: a track descriptor with `counter` set accepts only
    // counter events, while a plain slice track rejects counter events. Counter
    // signals are keyed by name as well so each signal gets its own descriptor.
    //
    // UUIDs are allocated sequentially from a trace-local namespace instead of
    // encoding the full u64 track id with multiply/add. That mapping cannot be
    // injective for all u64 inputs and previously wrapped/saturated into the
    // track-0 UUID (or the root descriptor). Sequential allocation is independent
    // of the numeric track id and remains collision-free while the namespace is
    // not exhausted. The check below panics rather than silently reusing an id;
    // exhausting the remaining u64 space would require an impossible number of
    // in-memory events on supported 64-bit targets.
    let mut tracks: BTreeMap<TrackKey, (u64, String)> = BTreeMap::new();
    let mut next_uuid = ROOT_TRACK_UUID
        .checked_add(1)
        .expect("root track UUID must leave room for child tracks");
    for ev in events {
        let key = track_key(ev);
        if let std::collections::btree_map::Entry::Vacant(slot) = tracks.entry(key) {
            let uuid = next_uuid;
            next_uuid = next_uuid
                .checked_add(1)
                .expect("track UUID namespace exhausted");
            let name = match &slot.key() {
                TrackKey::Slice(_) => ev.track_name.clone(),
                TrackKey::Counter {
                    track_id,
                    track_name,
                    name,
                } => counter_display_name(*track_id, track_name, name),
            };
            slot.insert((uuid, name));
        }
    }

    for (key, (uuid, track_name)) in &tracks {
        let is_counter = matches!(key, TrackKey::Counter { .. });
        packets.push(TracePacket {
            timestamp: None,
            trusted_packet_sequence_id: Some(TRUSTED_SEQ_ID),
            track_event: None,
            sequence_flags: None,
            track_descriptor: Some(TrackDescriptor {
                uuid: Some(*uuid),
                name: Some(track_name.clone()),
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
        let (uuid, _) = tracks
            .get(&track_key(ev))
            .expect("every event track was registered above");
        packets.push(TracePacket {
            timestamp: Some(ev.timestamp_ns),
            trusted_packet_sequence_id: Some(TRUSTED_SEQ_ID),
            track_event: Some(TrackEvent {
                r#type: Some(event_type),
                track_uuid: Some(*uuid),
                categories: if is_end || is_counter {
                    Vec::new()
                } else {
                    vec!["rtos".into()]
                },
                name: if is_end || ev.name.is_empty() {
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

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replaces a `.pftrace` file through a sibling temporary file.
///
/// The bytes are written and `sync_all`-ed to a uniquely named file in the same
/// directory, then renamed over `path`. On the tested platforms the rename
/// replaces a symlink entry rather than writing through it; parent-directory
/// symlinks/reparse points are outside this helper's trust boundary. If
/// encoding, allocation, writing, syncing or renaming fails, the temporary file
/// is removed and an error is returned. The destination is left untouched on
/// failure whenever the OS provides atomic rename semantics; no filesystem can
/// guarantee data durability after a power loss without filesystem-level
/// barriers, and the best-effort directory sync is Unix-only here.
pub fn write_pftrace_file(events: &[TraceEvent], path: &Path) -> Result<usize> {
    let bytes = encode_pftrace(events);
    if path.file_name().is_none() {
        return Err(swdscope_core::SwdScopeError::Trace(
            "trace output path has no file name".into(),
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let clock_nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut chosen = None;
    for attempt in 0..64u64 {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".swdscope-trace-{}-{clock_nonce}-{counter}-{attempt}.tmp",
            std::process::id(),
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(file) => {
                chosen = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let (tmp, mut file) = chosen.ok_or_else(|| {
        swdscope_core::SwdScopeError::Trace(
            "could not allocate a unique temporary trace file".into(),
        )
    })?;
    let write_result = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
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

    #[test]
    fn mixed_counter_and_slice_events_on_same_track_id_get_separate_tracks() {
        use std::collections::HashMap;

        let events = vec![
            TraceEvent {
                timestamp_ns: 1_000,
                track_id: 7,
                track_name: "Worker".into(),
                name: "Job".into(),
                kind: TraceEventKind::SliceBegin,
                value: None,
            },
            TraceEvent {
                timestamp_ns: 2_000,
                track_id: 7,
                track_name: "Worker".into(),
                name: "cpu_load".into(),
                kind: TraceEventKind::Counter,
                value: Some(42.5),
            },
            TraceEvent {
                timestamp_ns: 3_000,
                track_id: 7,
                track_name: "Worker".into(),
                name: "Job".into(),
                kind: TraceEventKind::SliceEnd,
                value: None,
            },
            TraceEvent {
                timestamp_ns: 3_500,
                track_id: 7,
                track_name: "Worker".into(),
                name: "marker".into(),
                kind: TraceEventKind::Instant,
                value: None,
            },
        ];

        let bytes = encode_pftrace(&events);
        let decoded = PerfettoTrace::decode(bytes.as_slice()).expect("valid protobuf");
        // 1 root + 2 descriptors (non-counter + counter) + 4 event packets.
        assert_eq!(decoded.packet.len(), 7);

        let mut descriptors: HashMap<u64, &TrackDescriptor> = HashMap::new();
        for packet in &decoded.packet {
            if let Some(desc) = packet.track_descriptor.as_ref()
                && desc.uuid != Some(ROOT_TRACK_UUID)
            {
                descriptors.insert(desc.uuid.unwrap(), desc);
            }
        }
        assert_eq!(
            descriptors.len(),
            2,
            "expected separate counter and non-counter descriptors"
        );

        let counter_desc = descriptors
            .values()
            .find(|d| d.counter.is_some())
            .expect("counter track descriptor must exist");
        let plain_desc = descriptors
            .values()
            .find(|d| d.counter.is_none())
            .expect("non-counter track descriptor must exist");
        assert_ne!(counter_desc.uuid, plain_desc.uuid);

        let mut slice_uuids = Vec::new();
        let mut counter_uuids = Vec::new();
        let mut instant_uuids = Vec::new();
        let mut seen_types = Vec::new();
        for packet in &decoded.packet {
            let Some(te) = packet.track_event.as_ref() else {
                continue;
            };
            let uuid = te.track_uuid.expect("event track_uuid");
            let event_type = te.r#type.expect("event type");
            seen_types.push(event_type);
            match event_type {
                1 | 2 => slice_uuids.push(uuid),
                3 => instant_uuids.push(uuid),
                4 => {
                    counter_uuids.push(uuid);
                    assert_eq!(te.double_counter_value, Some(42.5));
                }
                other => panic!("unexpected event type {other}"),
            }
        }
        assert_eq!(seen_types, vec![1, 4, 2, 3]);
        assert_eq!(slice_uuids.len(), 2);
        assert_eq!(
            slice_uuids[0], slice_uuids[1],
            "begin/end slices share UUID"
        );
        assert_eq!(instant_uuids.len(), 1);
        assert_eq!(
            instant_uuids[0], slice_uuids[0],
            "instant shares non-counter UUID"
        );
        assert_eq!(slice_uuids[0], plain_desc.uuid.unwrap());
        assert_eq!(counter_uuids.len(), 1);
        assert_eq!(counter_uuids[0], counter_desc.uuid.unwrap());
        assert_ne!(counter_uuids[0], slice_uuids[0]);
        assert_eq!(
            counter_desc.counter.as_ref().unwrap().unit_name.as_deref(),
            Some("val")
        );
    }

    #[test]
    fn full_u64_track_ids_never_collide_with_root_or_track_zero() {
        let events = vec![
            TraceEvent {
                timestamp_ns: 1,
                track_id: 0,
                track_name: "zero".into(),
                name: "start".into(),
                kind: TraceEventKind::Instant,
                value: None,
            },
            TraceEvent {
                timestamp_ns: 2,
                track_id: 1u64 << 63,
                track_name: "high-counter".into(),
                name: "first".into(),
                kind: TraceEventKind::Counter,
                value: Some(1.0),
            },
            TraceEvent {
                timestamp_ns: 3,
                track_id: (1u64 << 63) + 1,
                track_name: "high-counter".into(),
                name: "second".into(),
                kind: TraceEventKind::Counter,
                value: Some(2.0),
            },
            TraceEvent {
                timestamp_ns: 4,
                track_id: u64::MAX,
                track_name: "max".into(),
                name: "instant".into(),
                kind: TraceEventKind::Instant,
                value: None,
            },
        ];
        let decoded = PerfettoTrace::decode(encode_pftrace(&events).as_slice()).unwrap();
        let mut uuids = std::collections::HashSet::new();
        let mut counter_names = Vec::new();
        for desc in decoded
            .packet
            .iter()
            .filter_map(|p| p.track_descriptor.as_ref())
        {
            let uuid = desc.uuid.expect("descriptor UUID");
            assert!(uuid != 0, "zero is not a valid assigned track UUID");
            assert!(
                uuids.insert(uuid),
                "duplicate track descriptor UUID {uuid:#x}"
            );
            if desc.uuid != Some(ROOT_TRACK_UUID) && desc.counter.is_some() {
                counter_names.push(desc.name.clone().unwrap_or_default());
            }
        }
        assert_eq!(uuids.len(), 5, "root + four distinct logical tracks");
        assert!(uuids.contains(&ROOT_TRACK_UUID));
        assert_eq!(counter_names.len(), 2);
        assert!(counter_names.iter().any(|n| n == "high-counter / first"));
        assert!(counter_names.iter().any(|n| n == "high-counter / second"));

        let event_uuids: std::collections::HashSet<u64> = decoded
            .packet
            .iter()
            .filter_map(|p| p.track_event.as_ref())
            .map(|ev| ev.track_uuid.expect("event track UUID"))
            .collect();
        assert_eq!(
            event_uuids.len(),
            4,
            "each logical track has a distinct UUID"
        );
        assert!(event_uuids.iter().all(|uuid| uuids.contains(uuid)));
    }

    #[test]
    fn multiple_counters_on_one_track_keep_distinct_names_and_values() {
        let events = vec![
            TraceEvent {
                timestamp_ns: 10,
                track_id: 7,
                track_name: "Motor".into(),
                name: "i_q".into(),
                kind: TraceEventKind::Counter,
                value: Some(1.5),
            },
            TraceEvent {
                timestamp_ns: 20,
                track_id: 7,
                track_name: "Motor".into(),
                name: "i_d".into(),
                kind: TraceEventKind::Counter,
                value: Some(-0.25),
            },
        ];
        let decoded = PerfettoTrace::decode(encode_pftrace(&events).as_slice()).unwrap();
        let descriptors: Vec<_> = decoded
            .packet
            .iter()
            .filter_map(|p| p.track_descriptor.as_ref())
            .filter(|d| d.uuid != Some(ROOT_TRACK_UUID))
            .collect();
        assert_eq!(descriptors.len(), 2);
        let names: std::collections::HashSet<&str> = descriptors
            .iter()
            .filter_map(|d| d.name.as_deref())
            .collect();
        assert_eq!(
            names,
            std::collections::HashSet::from(["Motor / i_q", "Motor / i_d"])
        );
        assert_ne!(descriptors[0].uuid, descriptors[1].uuid);
        let events: Vec<_> = decoded
            .packet
            .iter()
            .filter_map(|p| p.track_event.as_ref())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name.as_deref(), Some("i_q"));
        assert_eq!(events[1].name.as_deref(), Some("i_d"));
        assert_ne!(events[0].track_uuid, events[1].track_uuid);
        assert_eq!(events[0].double_counter_value, Some(1.5));
        assert_eq!(events[1].double_counter_value, Some(-0.25));
    }

    fn atomic_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_trace_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_pftrace_file_replaces_atomically_and_leaves_no_temp_files() {
        let dir = atomic_test_dir("atomic");
        let path = dir.join("trace.pftrace");
        let first = vec![TraceEvent {
            timestamp_ns: 1,
            track_id: 1,
            track_name: "Task".into(),
            name: "first".into(),
            kind: TraceEventKind::Instant,
            value: None,
        }];
        let second = vec![TraceEvent {
            timestamp_ns: 2,
            track_id: 2,
            track_name: "Task".into(),
            name: "second".into(),
            kind: TraceEventKind::Instant,
            value: None,
        }];
        let written = write_pftrace_file(&first, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), written);
        assert!(PerfettoTrace::decode(std::fs::read(&path).unwrap().as_slice()).is_ok());

        let written = write_pftrace_file(&second, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), written);
        let decoded = PerfettoTrace::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            decoded
                .packet
                .iter()
                .filter_map(|p| p.track_event.as_ref())
                .next()
                .and_then(|e| e.name.as_deref()),
            Some("second")
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary trace files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_pftrace_file_replaces_symlink_instead_of_following_it() {
        let dir = atomic_test_dir("symlink");
        let target = dir.join("protected.txt");
        let link = dir.join("trace.pftrace");
        std::fs::write(&target, b"do not overwrite through a symlink").unwrap();
        #[cfg(unix)]
        let link_result = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let link_result = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(any(unix, windows)))]
        let link_result: std::io::Result<()> = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks unsupported on this target",
        ));
        if let Err(error) = link_result {
            #[cfg(windows)]
            {
                // The unprivileged Windows test token normally lacks
                // SeCreateSymbolicLinkPrivilege. Make the skip visible so CI
                // logs cannot mistake this for a passing symlink regression.
                eprintln!(
                    "SKIPPED write_pftrace_file_replaces_symlink_instead_of_following_it: cannot create a Windows file symlink ({error}); run on Linux/macOS or an elevated developer-mode runner to exercise this check"
                );
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            #[cfg(not(windows))]
            panic!("could not create test symlink on this platform: {error}");
        }
        write_pftrace_file(&[], &link).unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"do not overwrite through a symlink",
            "atomic replacement must not write through the link target"
        );
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink entry itself should be replaced by the trace file"
        );
        assert!(PerfettoTrace::decode(std::fs::read(&link).unwrap().as_slice()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn failed_atomic_replace_cleans_up_temp_file_and_preserves_destination() {
        let dir = atomic_test_dir("rename_failure");
        // A directory at the destination makes the final rename fail on both
        // Unix and Windows *after* the temporary file has been written.
        let destination = dir.join("trace.pftrace");
        std::fs::create_dir(&destination).unwrap();
        let sentinel = destination.join("keep.txt");
        std::fs::write(&sentinel, b"existing data").unwrap();
        let error = write_pftrace_file(&[], &destination).unwrap_err();
        assert!(
            !error.to_string().is_empty(),
            "rename failure should be reported"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"existing data");
        assert!(destination.is_dir());
        assert!(
            temp_files(&dir).is_empty(),
            "temporary file must be removed after a failed atomic replace"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_parent_directory_fails_without_creating_files() {
        let dir = atomic_test_dir("missing_parent");
        let destination = dir.join("not-created").join("trace.pftrace");
        assert!(write_pftrace_file(&[], &destination).is_err());
        assert!(temp_files(&dir).is_empty());
        assert!(!destination.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_atomic_writes_leave_one_complete_trace_and_no_temp_files() {
        const WRITERS: u64 = 8;
        let dir = atomic_test_dir("concurrent");
        let destination = dir.join("trace.pftrace");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS as usize));
        let mut threads = Vec::new();
        for writer in 0..WRITERS {
            let path = destination.clone();
            let waiting = std::sync::Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let events: Vec<TraceEvent> = (0..128)
                    .map(|index| TraceEvent {
                        timestamp_ns: writer * 1_000 + index,
                        track_id: writer,
                        track_name: format!("writer-{writer}"),
                        name: format!("event-{writer}-{index}"),
                        kind: TraceEventKind::Instant,
                        value: None,
                    })
                    .collect();
                waiting.wait();
                for _ in 0..16 {
                    write_pftrace_file(&events, &path).expect("atomic write should succeed");
                }
            }));
        }
        for thread in threads {
            thread.join().expect("writer thread must not panic");
        }
        let bytes = std::fs::read(&destination).unwrap();
        let decoded = PerfettoTrace::decode(bytes.as_slice()).expect("final trace is complete");
        let events: Vec<_> = decoded
            .packet
            .iter()
            .filter_map(|packet| packet.track_event.as_ref())
            .collect();
        assert_eq!(events.len(), 128, "one writer's complete trace must win");
        let winner = decoded
            .packet
            .iter()
            .filter_map(|packet| packet.track_descriptor.as_ref())
            .find(|desc| desc.parent_uuid == Some(ROOT_TRACK_UUID))
            .and_then(|desc| desc.name.clone())
            .expect("winner descriptor exists");
        let winner_id = winner
            .strip_prefix("writer-")
            .expect("descriptor name identifies the writer");
        assert!(
            events.iter().all(|event| event
                .name
                .as_deref()
                .is_some_and(|name| name.starts_with(&format!("event-{winner_id}-")))),
            "all events must belong to the same winning writer"
        );
        assert!(
            temp_files(&dir).is_empty(),
            "concurrent atomic writes must not leave temporary files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn new_trace_files_use_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = atomic_test_dir("mode");
        let destination = dir.join("trace.pftrace");
        write_pftrace_file(&[], &destination).unwrap();
        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
