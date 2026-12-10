//! SHA3-512 of arbitrary bytes through the tiny-keccak crate, patched to use the Keccak precompile.

#![no_main]
sp1_zkvm::entrypoint!(main);

use hash_guest::{Input, LaneBuf, xor};
use tiny_keccak::{Hasher, Sha3};

pub fn main() {
    let input = Input::read();
    let mut acc = [0u64; 8];
    let mut digest = LaneBuf::<8>::new();
    for set in input.sets() {
        let mut hasher = Sha3::v512();
        hasher.update(set);
        hasher.finalize(digest.bytes_mut());
        xor(&mut acc, &digest.0);
    }
    input.commit_folded(&acc);
}
