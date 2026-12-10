//! Sponges over the Keccak-f[1600] permutation: Keccak-256 as Ethereum uses it, and SHA3-384 and
//! SHA3-512 from FIPS 202. All three run on SP1's one Keccak precompile.
//!
//! A digest is held as the sponge's output lanes, so its bytes are the standard digest and a node
//! absorbs its children with plain 64-bit stores. Tree operations absorb whole lanes: a tag or a
//! length is one little-endian `u64` lane, so no operation pays for byte handling.

use core::marker::PhantomData;

use crate::hash::{Digest, Hasher, ImmHasher, PodDigest};

/// The permutation.
pub trait KeccakBackend {
    /// Runs Keccak-f[1600] on the state in place.
    ///
    /// SP1's prover only includes memory that a CPU load or store touched, so every lane must have
    /// been stored by the CPU before the first call on a state: each hash here starts from a state
    /// of zeros.
    fn keccak_f1600(state: &mut [u64; 25]);
}

/// A Keccak sponge with a digest of `W` 32-bit words, a rate of `RATE` bytes and the padding byte
/// `PAD`: `0x01` for the original Keccak, `0x06` for FIPS 202 SHA3.
pub struct KeccakSponge<B, const W: usize, const RATE: usize, const PAD: u8, const ID: u8>(
    PhantomData<B>,
);

/// Keccak-256, the hash Ethereum uses today. 32-byte digests, rate 136.
pub type Keccak256<B> = KeccakSponge<B, 8, 136, 0x01, 4>;
/// SHA3-384. 48-byte digests, rate 104.
pub type Sha3_384<B> = KeccakSponge<B, 12, 104, 0x06, 5>;
/// SHA3-512. 64-byte digests, rate 72.
pub type Sha3_512<B> = KeccakSponge<B, 16, 72, 0x06, 6>;

/// The absorbing half of a sponge, one lane at a time. Every operation here absorbs a length known
/// when it is compiled, so the position is a constant at each step and the code is straight-line.
struct Sponge<B, const RATE: usize> {
    state: [u64; 25],
    /// The next lane to absorb into.
    at: usize,
    /// No permutation yet, so the state is still zero and a lane can be stored without an XOR.
    fresh: bool,
    _backend: PhantomData<B>,
}

impl<B: KeccakBackend, const RATE: usize> Sponge<B, RATE> {
    const RATE_LANES: usize = RATE / 8;

    #[inline(always)]
    fn new() -> Self {
        Self {
            state: [0; 25],
            at: 0,
            fresh: true,
            _backend: PhantomData,
        }
    }

    #[inline(always)]
    fn lane(&mut self, lane: u64) {
        if self.fresh {
            self.state[self.at] = lane;
        } else {
            self.state[self.at] ^= lane;
        }
        self.at += 1;
        if self.at == Self::RATE_LANES {
            B::keccak_f1600(&mut self.state);
            self.at = 0;
            self.fresh = false;
        }
    }

    #[inline(always)]
    fn lanes(&mut self, lanes: &[u64]) {
        for lane in lanes {
            self.lane(*lane);
        }
    }

    /// Absorbs bytes of any length, with 64-bit loads when they are 8-aligned, as witness data is.
    #[inline(always)]
    fn bytes(&mut self, data: &[u8]) -> u64 {
        let full = data.len() / 8;
        if data.as_ptr().addr().is_multiple_of(8) {
            // SAFETY: the start is 8-aligned and `full` lanes lie within the slice.
            let lanes = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u64>(), full) };
            for lane in lanes {
                self.lane(u64::from_le(*lane));
            }
        } else {
            for chunk in data.as_chunks::<8>().0 {
                self.lane(u64::from_le_bytes(*chunk));
            }
        }
        let mut tail = 0u64;
        for (i, byte) in data[full * 8..].iter().enumerate() {
            tail |= (*byte as u64) << (8 * i);
        }
        tail
    }

    /// Pads after `tail`, the last lane's message bytes, which take `tail_bytes` of its 8 bytes,
    /// and gives the state after the last permutation.
    #[inline(always)]
    fn finish<const PAD: u8>(mut self, tail: u64, tail_bytes: usize) -> [u64; 25] {
        let last = tail | ((PAD as u64) << (8 * tail_bytes));
        if self.fresh {
            self.state[self.at] = last;
        } else {
            self.state[self.at] ^= last;
        }
        self.state[Self::RATE_LANES - 1] ^= 0x80 << 56;
        B::keccak_f1600(&mut self.state);
        self.state
    }
}

impl<B: KeccakBackend, const W: usize, const RATE: usize, const PAD: u8, const ID: u8>
    KeccakSponge<B, W, RATE, PAD, ID>
where
    Digest<W>: PodDigest,
{
    #[inline(always)]
    fn sponge() -> Sponge<B, RATE> {
        Sponge::new()
    }

    /// The first `W / 2` lanes of the final state.
    #[inline(always)]
    fn digest(state: &[u64; 25]) -> Digest<W> {
        let mut digest = Digest::<W>::ZERO;
        digest.lanes_mut().copy_from_slice(&state[..W / 2]);
        digest
    }

    /// The standard digest of bytes, which records and payloads use.
    pub fn hash_bytes(data: &[u8]) -> Digest<W> {
        let mut sponge = Self::sponge();
        let tail = sponge.bytes(data);
        Self::digest(&sponge.finish::<PAD>(tail, data.len() % 8))
    }
}

impl<B: KeccakBackend, const W: usize, const RATE: usize, const PAD: u8, const ID: u8> Hasher
    for KeccakSponge<B, W, RATE, PAD, ID>
where
    Digest<W>: PodDigest,
{
    type Digest = Digest<W>;
    const ID: u8 = ID;

    fn bytes(data: &[u8]) -> Digest<W> {
        Self::hash_bytes(data)
    }

    /// The tag as one lane, then the previous commitment, the key and the argument.
    #[inline(always)]
    fn chain(prev: &Digest<W>, tag: u32, key: &Digest<W>, arg: &Digest<W>) -> Digest<W> {
        let mut sponge = Self::sponge();
        sponge.lane(tag as u64);
        sponge.lanes(prev.lanes());
        sponge.lanes(key.lanes());
        sponge.lanes(arg.lanes());
        Self::digest(&sponge.finish::<PAD>(0, 0))
    }

    fn export(digest: &Digest<W>) -> <Digest<W> as PodDigest>::Bytes {
        digest.to_le_bytes()
    }

    fn import(bytes: &<Digest<W> as PodDigest>::Bytes) -> Digest<W> {
        Digest::<W>::from_le_bytes(bytes)
    }
}

impl<B: KeccakBackend, const W: usize, const RATE: usize, const PAD: u8, const ID: u8> ImmHasher
    for KeccakSponge<B, W, RATE, PAD, ID>
where
    Digest<W>: PodDigest,
{
    const EMPTY: Digest<W> = Digest::<W>::ZERO;

    /// Both children: one permutation for Keccak-256 and SHA3-384, two for SHA3-512, whose 128
    /// bytes overrun its 72-byte rate.
    #[inline(always)]
    fn node(left: &Digest<W>, right: &Digest<W>) -> Digest<W> {
        let mut sponge = Self::sponge();
        sponge.lanes(left.lanes());
        sponge.lanes(right.lanes());
        Self::digest(&sponge.finish::<PAD>(0, 0))
    }

    #[inline(always)]
    fn leaf(key: &Digest<W>, value: &Digest<W>, next_key: &Digest<W>) -> Digest<W> {
        let mut sponge = Self::sponge();
        sponge.lanes(key.lanes());
        sponge.lanes(value.lanes());
        sponge.lanes(next_key.lanes());
        Self::digest(&sponge.finish::<PAD>(0, 0))
    }

    /// The root, then the length as one little-endian lane.
    #[inline(always)]
    fn bind(internal_root: &Digest<W>, length: u64) -> Digest<W> {
        let mut sponge = Self::sponge();
        sponge.lanes(internal_root.lanes());
        sponge.lane(length);
        Self::digest(&sponge.finish::<PAD>(0, 0))
    }

    /// The sequence in the last two words, most significant first, so digest order is numeric
    /// order.
    #[inline(always)]
    fn encode_sequence(sequence: u64) -> Digest<W> {
        let mut digest = Digest::<W>::ZERO;
        digest.0[W - 2] = (sequence >> 32) as u32;
        digest.0[W - 1] = sequence as u32;
        digest
    }
}
