#![no_main]

extern crate proto;

use libfuzzer_sys::fuzz_target;
use proto::{
    fuzzing::{PacketParams, PartialDecode},
    FixedLengthConnectionIdParser, DEFAULT_SUPPORTED_VERSIONS, QUIC_VERSION_2,
};

fuzz_target!(|data: PacketParams| {
    let len = data.buf.len();
    let mut supported_versions = DEFAULT_SUPPORTED_VERSIONS.to_vec();
    supported_versions.push(QUIC_VERSION_2);
    if let Ok(decoded) = PartialDecode::new(
        data.buf,
        &FixedLengthConnectionIdParser::new(data.local_cid_len),
        &supported_versions,
        data.grease_quic_bit,
    ) {
        match decoded.1 {
            Some(x) => assert_eq!(len, decoded.0.len() + x.len()),
            None => assert_eq!(len, decoded.0.len()),
        }
    }
});
