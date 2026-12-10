//! A Merkle node of two 48-byte children with one raw Keccak precompile call on native lanes.
//!
//! This is standard SHA3-384 of 96 bytes: the message is 12 little-endian lanes, which fit the rate
//! of 104 bytes together with the padding, and the digest is the first 6 lanes of the state.

#![no_main]
sp1_zkvm::entrypoint!(main);

use hash_guest::{Input, xor};
use sp1_zkvm::syscalls::syscall_keccak_permute;

pub fn main() {
    let input = Input::read();
    let mut acc = [0u64; 6];
    for node in input.lanes::<12>() {
        let mut state = [0u64; 25];
        state[..12].copy_from_slice(node);
        // SHA-3 padding with a rate of 104 bytes: 0x06 right after the 96-byte message, and 0x80 in
        // the last byte of the rate. Both fall in lane 12.
        state[12] = 0x06 | 0x80 << 56;
        syscall_keccak_permute(&mut state);
        let lanes: [u64; 6] = core::array::from_fn(|i| state[i]);
        xor(&mut acc, &lanes);
    }
    input.commit_folded(&acc);
}
