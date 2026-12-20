use std::path::PathBuf;
use std::process::Command;

use swdscope_core::TraceEventKind;
use swdscope_protocol::{TargetSdkDecoder, TargetSdkPacket};

#[test]
fn c_target_sdk_header_frames_decode_bit_exact_in_rust() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = std::env::temp_dir().join(format!("swdscope_sdk_interop_{}", std::process::id()));
    let c_src = tmp.with_extension("c");
    let exe = tmp.with_extension("bin");

    let code = r#"
#define SWDSCOPE_IMPLEMENTATION
#define SWDSCOPE_USE_INTERNAL_RING
#include "target-sdk/c/swdscope_target.h"
#include <stdio.h>

int main(void) {
    static const char too_long[] =
        "aaaaaaaaaa" "aaaaaaaaaa" "aaaaaaaaaa" "aaaaaaaaaa"
        "aaaaaaaaaa" "aaaaaaaaaa" "aaaaaaaaaa";
    if (swdscope_trace_register(5u, NULL) != 0u) return 2;
    if (swdscope_trace_register(5u, "") != 0u) return 3;
    if (swdscope_trace_register(5u, too_long) != 0u) return 4;
    SWDSCOPE_REGISTER_TRACK(4u, "motor_foc");

    SWDSCOPE_CAPTURE(10000u, 1.25f, -0.5f, 24.0f);
    SWDSCOPE_CAPTURE(10050u, 2.50f,  0.75f, 23.8f);
    SWDSCOPE_TRACE_BEGIN(10010u, 4u);
    SWDSCOPE_TRACE_END(10035u, 4u);
    swdscope_trace_event(10040u, 99u, SWDSCOPE_TRACE_COUNTER, 3.75f);
    if (swdscope_trace_event(10050u, 99u, 0u, 1.0f) != 0u) return 5;
    if (swdscope_trace_event(10060u, 99u, 5u, 1.0f) != 0u) return 6;

    uint8_t out[512];
    size_t n = swdscope_ring_read(out, sizeof(out));
    fwrite(out, 1, n, stdout);
    return 0;
}
"#;
    std::fs::write(&c_src, code).expect("write temp C test");

    let mut outputs = Vec::new();
    for (index, standard) in ["c11", "c99"].into_iter().enumerate() {
        let compile = Command::new("cc")
            .args([
                &format!("-std={standard}"),
                "-Wall",
                "-Wextra",
                "-Werror",
                "-pedantic",
            ])
            .arg(format!("-I{}", repo_root.display()))
            .arg(&c_src)
            .arg("-o")
            .arg(&exe)
            .output();

        let Ok(compile_out) = compile else {
            if index == 0 {
                // Skip only if no C compiler is present in environment
                let _ = std::fs::remove_file(&c_src);
                return;
            }
            break;
        };
        assert!(
            compile_out.status.success(),
            "C SDK {standard} compilation failed: {}",
            String::from_utf8_lossy(&compile_out.stderr)
        );
        let run_out = Command::new(&exe).output().expect("run C SDK emitter");
        assert!(run_out.status.success(), "C SDK {standard} emitter failed");
        outputs.push((standard, run_out.stdout));
    }
    let _ = std::fs::remove_file(&c_src);
    let _ = std::fs::remove_file(&exe);
    assert_eq!(outputs.len(), 2, "expected both C11 and C99 builds");
    assert_eq!(
        outputs[0].1, outputs[1].1,
        "C11 and C99 SDK emitters must produce identical wire bytes"
    );
    let raw_bytes = outputs.into_iter().next().expect("C11 output").1;
    assert!(!raw_bytes.is_empty());

    // Decode byte-by-byte in Rust TargetSdkDecoder to verify framing + CRC-16/CCITT + endianness
    let mut dec = TargetSdkDecoder::new();
    let mut packets = Vec::new();
    for b in raw_bytes {
        packets.extend(dec.feed_bytes(&[b]));
    }
    assert_eq!(dec.crc_errors, 0);
    assert_eq!(dec.seq_drops, 0);
    assert_eq!(packets.len(), 5);
    assert_eq!(dec.packets_ok, 6); // 5 events + 1 consumed metadata packet

    match &packets[0] {
        TargetSdkPacket::Samples {
            seq,
            timestamp_us,
            values,
        } => {
            assert_eq!(*seq, 0);
            assert_eq!(*timestamp_us, 10_000);
            assert_eq!(values, &[1.25f32, -0.5f32, 24.0f32]);
        }
        other => panic!("unexpected packet 0: {other:?}"),
    }
    match &packets[1] {
        TargetSdkPacket::Samples {
            seq,
            timestamp_us,
            values,
        } => {
            assert_eq!(*seq, 1);
            assert_eq!(*timestamp_us, 10_050);
            assert_eq!(values, &[2.50f32, 0.75f32, 23.8f32]);
        }
        other => panic!("unexpected packet 1: {other:?}"),
    }
    match &packets[2] {
        TargetSdkPacket::Trace(ev) => {
            assert_eq!(ev.kind, TraceEventKind::SliceBegin);
            assert_eq!(ev.track_id, 4);
            assert_eq!(ev.track_name, "motor_foc");
            assert_eq!(ev.name, "motor_foc");
            assert_eq!(ev.timestamp_ns, 10_010_000);
        }
        other => panic!("unexpected packet 2: {other:?}"),
    }
    match &packets[3] {
        TargetSdkPacket::Trace(ev) => {
            assert_eq!(ev.kind, TraceEventKind::SliceEnd);
            assert_eq!(ev.track_id, 4);
            assert_eq!(ev.track_name, "motor_foc");
            assert_eq!(ev.name, "motor_foc");
            assert_eq!(ev.timestamp_ns, 10_035_000);
        }
        other => panic!("unexpected packet 3: {other:?}"),
    }
    match &packets[4] {
        TargetSdkPacket::Trace(ev) => {
            assert_eq!(ev.kind, TraceEventKind::Counter);
            assert_eq!(ev.track_id, 99);
            assert_eq!(ev.track_name, "Track_99");
            assert_eq!(ev.name, "Event_99");
            assert_eq!(ev.value, Some(3.75));
        }
        other => panic!("unexpected packet 4: {other:?}"),
    }
}
