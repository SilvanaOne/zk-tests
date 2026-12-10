//! The indexed map, one witness per batch, with BLAKE3 in plain instructions: SP1 has no BLAKE3 precompile.

#![no_main]
sp1_zkvm::entrypoint!(main);

use merkle_guest::Zk;
use merkle_map::{hash::Blake3, imm::batch};

pub fn main() {
    merkle_guest::run(batch::run::<Blake3<Zk>>);
}
