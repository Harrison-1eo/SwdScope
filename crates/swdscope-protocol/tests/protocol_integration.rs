use std::path::PathBuf;

use swdscope_protocol::{BinaryFrameDecoder, ProtocolConfig};

#[test]
fn loads_example_protocol_yaml_and_decodes_frames() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/mock_foc_motor/protocol.yaml");
    let cfg = ProtocolConfig::load_from_path(&path).expect("failed to load example protocol.yaml");
    let mut dec = BinaryFrameDecoder::new(cfg).unwrap();

    let raw = dec.encode_frame(&[250_000.0, 2.345, 24.12, 3.0]).unwrap();
    let frames = dec.feed_bytes(&raw, 0.0);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].device_timestamp_us, Some(250_000));
    assert!((frames[0].signals[0].1 - 2.345).abs() < 1e-3);
    assert!((frames[0].signals[1].1 - 24.12).abs() < 1e-2);
    assert!((frames[0].signals[2].1 - 3.0).abs() < 1e-6);
}
