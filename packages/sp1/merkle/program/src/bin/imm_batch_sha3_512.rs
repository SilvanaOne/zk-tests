//! The indexed map, one witness per batch, with SHA3-512 and 64-byte digests through the Keccak precompile.

#![no_main]
sp1_zkvm::entrypoint!(main);

use merkle_guest::Zk;
use merkle_map::{hash::Sha3_512, imm::batch};

pub fn main() {
    merkle_guest::run(batch::run::<Sha3_512<Zk>>);
}
