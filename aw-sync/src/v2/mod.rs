//! aw-sync v2: immutable JSONL+zstd segment format
//!
//! Layout under the sync root:
//!   devices/{device_id}/manifest.json
//!   devices/{device_id}/{bucket_slug}.{gen:08d}.jsonl.zst
//!
//! Gated by the `sync-v2` feature flag. No existing sync code paths are
//! modified; this module is entirely additive.

pub mod manifest;
pub mod reader;
pub mod segment;

pub use manifest::{BucketEntry, Manifest, SegmentEntry};
pub use reader::{
    BucketSegmentIter, DecodedSegment, ReadError, ReadOutcome, ReaderLimits, RetryReason,
    SegmentReader,
};
pub use segment::{ReplaceRange, SegmentHeader, SegmentWriter};

/// SHA-256 of `bytes` as lowercase hex, the form segment checksums have in the manifest.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Maximum format version this build understands.
pub const MAX_V: u32 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_hex_matches_the_known_digest_of_abc() {
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
