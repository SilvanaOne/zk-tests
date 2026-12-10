//! The hash backends on the host, counting the precompile calls a guest would make for the same
//! work: SHA-256 blocks through the `sha2` crate (with the ARMv8 SHA-2 instructions on Apple
//! Silicon), SP1's Poseidon2 permutation, and Keccak-f[1600] through the `keccak` crate (with the
//! ARMv8 SHA-3 instructions). BLAKE3 has no precompile, so its compressions are counted apart.

use std::{
    cell::{Cell, UnsafeCell},
    sync::LazyLock,
};

use merkle_map::hash::{Blake3Backend, KeccakBackend, PermBackend, PermState, ShaBackend};
use serde::{Deserialize, Serialize};
use slop_algebra::{AbstractField, PrimeField32};
use slop_symmetric::Permutation;
use sp1_primitives::{SP1Field, SP1Perm, poseidon2_init};

/// Invocation counts of the hash precompiles. A count missing from an earlier result is zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyscallCounts {
    pub sha_extend: u64,
    pub sha_compress: u64,
    pub poseidon2: u64,
    pub keccak_permute: u64,
}

/// Hash work with no precompile, counted on the host only: the executor cannot check it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostCounts {
    pub blake3_compress: u64,
}

const NO_CALLS: SyscallCounts = SyscallCounts {
    sha_extend: 0,
    sha_compress: 0,
    poseidon2: 0,
    keccak_permute: 0,
};

thread_local! {
    static COUNTS: Cell<SyscallCounts> = const { Cell::new(NO_CALLS) };
    static HOST_COUNTS: Cell<HostCounts> = const { Cell::new(HostCounts { blake3_compress: 0 }) };
    static SCHEDULE: UnsafeCell<[u64; 64]> = const { UnsafeCell::new([0; 64]) };
}

/// Returns the calls counted on this thread since the last call.
pub fn take_counts() -> SyscallCounts {
    COUNTS.take()
}

/// Returns the host-only counts on this thread since the last call.
pub fn take_host_counts() -> HostCounts {
    HOST_COUNTS.take()
}

fn count(update: impl FnOnce(&mut SyscallCounts)) {
    let mut counts = COUNTS.get();
    update(&mut counts);
    COUNTS.set(counts);
}

static PERMUTATION: LazyLock<SP1Perm> = LazyLock::new(poseidon2_init);

/// The Keccak backend, chosen once: the ARMv8 SHA-3 instructions when the CPU has them.
static KECCAK: LazyLock<keccak::Keccak> = LazyLock::new(keccak::Keccak::new);

/// The host backend.
pub struct Native;

impl ShaBackend for Native {
    fn schedule() -> *mut [u64; 64] {
        SCHEDULE.with(UnsafeCell::get)
    }

    unsafe fn extend(_w: *mut [u64; 64]) {
        // The host compresses from the message words alone.
        count(|counts| counts.sha_extend += 1);
    }

    unsafe fn compress(w: *const [u64; 64], state: &mut [u64; 8]) {
        let mut block = [0u8; 64];
        for (index, bytes) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            // SAFETY: the caller initialized at least the first 16 words of the schedule.
            let word = unsafe { w.cast::<u64>().add(index).read() } as u32;
            *bytes = word.to_be_bytes();
        }
        let mut words: [u32; 8] = core::array::from_fn(|i| state[i] as u32);
        sha2::compress256(&mut words, &[block.into()]);
        *state = words.map(u64::from);
        count(|counts| counts.sha_compress += 1);
    }

    fn note_crate_blocks(blocks: u64) {
        count(|counts| {
            counts.sha_extend += blocks;
            counts.sha_compress += blocks;
        });
    }
}

impl PermBackend for Native {
    unsafe fn permute(state: *mut PermState) {
        // SAFETY: the caller provides 16 initialized elements.
        let state = unsafe { &mut *state };
        let mut elements = state.0.map(SP1Field::from_canonical_u32);
        PERMUTATION.permute_mut(&mut elements);
        state.0 = elements.map(|element| element.as_canonical_u32());
        count(|counts| counts.poseidon2 += 1);
    }
}

impl KeccakBackend for Native {
    fn keccak_f1600(state: &mut [u64; 25]) {
        KECCAK.with_f1600(|f1600| f1600(state));
        count(|counts| counts.keccak_permute += 1);
    }
}

impl Blake3Backend for Native {
    fn note_compression() {
        let mut counts = HOST_COUNTS.get();
        counts.blake3_compress += 1;
        HOST_COUNTS.set(counts);
    }
}

#[cfg(test)]
mod tests {
    use merkle_map::hash::{ImmHasher, POSEIDON_EMPTY, Poseidon2, tag};

    use super::*;

    /// `EMPTY` is the hash of a tag, so it cannot be a node or leaf hash without a collision.
    #[test]
    fn poseidon_empty_is_the_hash_of_its_tag() {
        let mut state = PermState([0; 16]);
        state.0[15] = tag::EMPTY;
        // SAFETY: the state is 16 canonical elements.
        unsafe { Native::permute(&mut state) };
        let expected: [u32; 8] = core::array::from_fn(|i| state.0[i]);
        assert_eq!(
            POSEIDON_EMPTY.0, expected,
            "set POSEIDON_EMPTY to {expected:?}"
        );
        assert_eq!(Poseidon2::<Native>::EMPTY.0, expected);
    }
}
