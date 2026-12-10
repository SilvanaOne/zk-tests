//! The indexed map, one witness per batch, with Keccak-256 through the Keccak precompile.

#![no_main]
sp1_zkvm::entrypoint!(main);

use merkle_guest::Zk;
use merkle_map::{hash::Keccak256, imm::batch};

pub fn main() {
    merkle_guest::run(batch::run::<Keccak256<Zk>>);
}
