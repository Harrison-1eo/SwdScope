pub mod binary;
pub mod cobs;
pub mod crc;
pub mod target_sdk;
pub mod text;

pub use binary::{
    BinaryFrameDecoder, CrcAlgorithm, CrcConfig, DecodedBinaryFrame, FieldRole, FieldType,
    FramingConfig, FramingMode, ProtocolConfig, ProtocolField, ProtocolStats,
};
pub use cobs::{cobs_decode, cobs_encode};
pub use crc::{checksum8, crc16_ccitt, crc16_modbus, crc32_ieee};
pub use target_sdk::{TargetSdkDecoder, TargetSdkPacket};
pub use text::{TextOutput, TextSample, TextStreamDecoder};
