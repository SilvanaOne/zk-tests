//! BLAKE3 of arbitrary bytes through the blake3 crate. SP1 has no BLAKE3 precompile, so this runs
//! the crate's portable code as plain RISC-V.

#![no_main]
sp1_zkvm::entrypoint!(main);

use hash_guest::{DigestBuf, Input};

pub fn main() {
    let input = Input::read();
    let mut acc = [0u64; 4];
    let mut digest = DigestBuf::default();
    for set in input.sets() {
        digest.0 = *blake3::hash(set).as_bytes();
        digest.xor_into(&mut acc);
    }
    input.commit(&acc);
}
