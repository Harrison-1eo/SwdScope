use swdscope_core::{Result, SwdScopeError};

/// Encodes `src` using Consistent Overhead Byte Stuffing (COBS), without trailing `0x00` delimiter.
pub fn cobs_encode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + src.len() / 254 + 2);
    let mut code_idx = 0usize;
    out.push(0); // placeholder for first code byte
    let mut code: u8 = 1;

    for &byte in src {
        if byte == 0 {
            out[code_idx] = code;
            code_idx = out.len();
            out.push(0);
            code = 1;
        } else {
            out.push(byte);
            code += 1;
            if code == 0xFF {
                out[code_idx] = code;
                code_idx = out.len();
                out.push(0);
                code = 1;
            }
        }
    }
    out[code_idx] = code;
    out
}

/// Decodes a COBS-encoded slice (without trailing `0x00` delimiter).
pub fn cobs_decode(src: &[u8]) -> Result<Vec<u8>> {
    if src.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(src.len());
    let mut idx = 0usize;
    while idx < src.len() {
        let code = src[idx];
        if code == 0 {
            return Err(SwdScopeError::Protocol(
                "unexpected 0x00 byte inside COBS payload".into(),
            ));
        }
        idx += 1;
        let block_len = (code - 1) as usize;
        if idx + block_len > src.len() {
            return Err(SwdScopeError::Protocol("truncated COBS frame".into()));
        }
        out.extend_from_slice(&src[idx..idx + block_len]);
        idx += block_len;
        if code < 0xFF && idx < src.len() {
            out.push(0);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cobs_roundtrip_with_zeros_and_long_runs() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0, 0, 0],
            vec![1, 2, 0, 3, 4, 0, 5],
            (1..=255).cycle().take(600).collect(),
        ];
        for case in cases {
            let enc = cobs_encode(&case);
            assert!(!enc.contains(&0), "COBS output must never contain 0x00");
            let dec = cobs_decode(&enc).unwrap();
            assert_eq!(dec, case);
        }
    }
}
