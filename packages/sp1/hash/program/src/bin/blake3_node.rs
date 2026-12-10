//! A Merkle node with one BLAKE3 compression on native words. SP1 has no BLAKE3 precompile, so this
//! is plain RISC-V.
//!
//! This is standard BLAKE3 of 64 bytes: one block, which starts and ends the only chunk, so its
//! compression is also the root. The 16 input words are the little-endian message words and the
//! digest is the 8 output words, so a tree that holds its digests as words pays no conversion.

#![no_main]
sp1_zkvm::entrypoint!(main);

use hash_guest::{
    Input, pack_words,
    raw_blake3::{CHUNK_END, CHUNK_START, IV, ROOT, compress},
};

pub fn main() {
    let input = Input::read();
    let mut acc = [0u64; 8];
    for node in input.node_words() {
        let digest = compress(&IV, node, 0, 64, CHUNK_START | CHUNK_END | ROOT);
        for (a, word) in acc.iter_mut().zip(digest) {
            *a ^= word as u64;
        }
    }
    input.commit(&pack_words(&acc));
}
