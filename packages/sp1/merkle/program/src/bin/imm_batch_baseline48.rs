//! The indexed map, one witness per batch, with no hash and 48-byte digests: everything a hashed
//! batch does but the hashing. It proves nothing about the state.

#![no_main]
sp1_zkvm::entrypoint!(main);

use merkle_map::{hash::NoHash, imm::batch};

pub fn main() {
    merkle_guest::run(batch::run::<NoHash<12>>);
}
