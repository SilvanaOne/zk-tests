//! The indexed map, one witness per batch, with SHA3-384 and 48-byte digests through the Keccak precompile.

#![no_main]
sp1_zkvm::entrypoint!(main);

use merkle_guest::Zk;
use merkle_map::{hash::Sha3_384, imm::batch};

pub fn main() {
    merkle_guest::run(batch::run::<Sha3_384<Zk>>);
}
