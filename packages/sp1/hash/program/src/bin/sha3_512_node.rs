//! A Merkle node of two 64-byte children with two raw Keccak precompile calls on native lanes.
//!
//! This is standard SHA3-512 of 128 bytes: the message is 16 little-endian lanes, absorbed as the
//! 9 lanes of the 72-byte rate and then 7 lanes with the padding, and the digest is the first 8
//! lanes of the state.

#![no_main]
sp1_zkvm::entrypoint!(main);

use hash_guest::{Input, xor};
use sp1_zkvm::syscalls::syscall_keccak_permute;

pub fn main() {
    let input = Input::read();
    let mut acc = [0u64; 8];
    for node in input.lanes::<16>() {
        let mut state = [0u64; 25];
        state[..9].copy_from_slice(&node[..9]);
        syscall_keccak_permute(&mut state);
        for (lane, word) in state.iter_mut().zip(&node[9..]) {
            *lane ^= word;
        }
        // SHA-3 padding with a rate of 72 bytes: 0x06 right after the last 56 bytes of the
        // message, and 0x80 in the last byte of the rate.
        state[7] ^= 0x06;
        state[8] ^= 0x80 << 56;
        syscall_keccak_permute(&mut state);
        let lanes: [u64; 8] = core::array::from_fn(|i| state[i]);
        xor(&mut acc, &lanes);
    }
    input.commit_folded(&acc);
}
