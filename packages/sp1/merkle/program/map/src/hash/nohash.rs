//! No hash, as a baseline. Each tree operation combines its inputs with one subtraction or XOR per
//! 64-bit lane and argument, and a constant. Hashing bytes adds up their lanes, then multiplies
//! each output lane by an odd constant, so keys sort as randomly as hashed keys do, even from short
//! sequential preimages. A guest with this profile reads the witness, walks the tree and commits
//! the result just as one with a real hash of the same width does. The difference between the two
//! is what the hash costs, less this mix: two to four instructions per lane per operation.
//!
//! This is not a hash. Collisions are trivial to make, so a proof with it shows nothing about the
//! state. Each operation is still a bijection in each argument and its arguments are not
//! interchangeable, so a changed witness still changes the root it gives.

use crate::hash::{Digest, Hasher, ImmHasher, PodDigest};

/// Odd constants from splitmix64, a different one per operation.
const NODE: u64 = 0x9e37_79b9_7f4a_7c15;
const LEAF: u64 = 0xbf58_476d_1ce4_e5b9;
const BIND: u64 = 0x94d0_49bb_1331_11eb;
const CHAIN: u64 = 0xd6e8_feb8_6659_fd93;
const BYTES: u64 = 0xa076_1d64_78bd_642f;
/// The multiplier that spreads hashed bytes: odd, so multiplying by it is a bijection.
const SPREAD: u64 = 0xe703_7ed1_a0b4_28db;

/// `W` 32-bit words: 8 for 32-byte digests, 12 for 48 and 16 for 64.
pub struct NoHash<const W: usize = 8>;

/// An operation's constant for one lane, so lanes differ.
#[inline(always)]
const fn constant(base: u64, lane: usize) -> u64 {
    base.rotate_left(8 * lane as u32) ^ lane as u64
}

#[inline(always)]
fn from_lanes<const W: usize>(lane: impl Fn(usize) -> u64) -> Digest<W>
where
    Digest<W>: PodDigest,
{
    let mut digest = Digest::<W>::ZERO;
    for (i, out) in digest.lanes_mut().iter_mut().enumerate() {
        *out = lane(i);
    }
    digest
}

impl<const W: usize> Hasher for NoHash<W>
where
    Digest<W>: PodDigest,
{
    type Digest = Digest<W>;
    const ID: u8 = 0x80 + W as u8;

    /// Adds the bytes into the lanes in turn, then the length, then multiplies each lane by an odd
    /// constant, which spreads inputs that differ only in their low bits.
    fn bytes(data: &[u8]) -> Digest<W> {
        let mut digest = from_lanes::<W>(|i| constant(BYTES, i));
        let lanes = digest.lanes_mut();
        let mut slot = 0;
        let mut fold = |lane: u64| {
            lanes[slot] = lanes[slot].wrapping_add(lane);
            slot += 1;
            if slot == W / 2 {
                slot = 0;
            }
        };
        let full = data.len() / 8;
        if data.as_ptr().addr().is_multiple_of(8) {
            // SAFETY: the start is 8-aligned and `full` lanes lie within the slice.
            let words = unsafe { core::slice::from_raw_parts(data.as_ptr().cast::<u64>(), full) };
            for word in words {
                fold(u64::from_le(*word));
            }
        } else {
            for chunk in data.as_chunks::<8>().0 {
                fold(u64::from_le_bytes(*chunk));
            }
        }
        let mut tail = 0u64;
        for (i, byte) in data[full * 8..].iter().enumerate() {
            tail |= (*byte as u64) << (8 * i);
        }
        fold(tail);
        lanes[0] ^= data.len() as u64;
        for lane in lanes.iter_mut() {
            *lane = lane.wrapping_mul(SPREAD);
        }
        digest
    }

    /// The tag goes into the first lane only.
    #[inline(always)]
    fn chain(prev: &Digest<W>, tag: u32, key: &Digest<W>, arg: &Digest<W>) -> Digest<W> {
        let (p, k, a) = (prev.lanes(), key.lanes(), arg.lanes());
        let mut digest = from_lanes(|i| p[i].wrapping_sub(k[i]) ^ a[i] ^ constant(CHAIN, i));
        digest.lanes_mut()[0] ^= tag as u64;
        digest
    }

    fn export(digest: &Digest<W>) -> <Digest<W> as PodDigest>::Bytes {
        digest.to_le_bytes()
    }

    fn import(bytes: &<Digest<W> as PodDigest>::Bytes) -> Digest<W> {
        Digest::<W>::from_le_bytes(bytes)
    }
}

impl<const W: usize> ImmHasher for NoHash<W>
where
    Digest<W>: PodDigest,
{
    const EMPTY: Digest<W> = Digest::<W>::ZERO;

    #[inline(always)]
    fn node(left: &Digest<W>, right: &Digest<W>) -> Digest<W> {
        let (l, r) = (left.lanes(), right.lanes());
        from_lanes(|i| l[i].wrapping_sub(r[i]) ^ constant(NODE, i))
    }

    #[inline(always)]
    fn leaf(key: &Digest<W>, value: &Digest<W>, next_key: &Digest<W>) -> Digest<W> {
        let (k, v, n) = (key.lanes(), value.lanes(), next_key.lanes());
        from_lanes(|i| k[i].wrapping_sub(v[i]) ^ n[i] ^ constant(LEAF, i))
    }

    /// The length goes into the first lane only.
    #[inline(always)]
    fn bind(internal_root: &Digest<W>, length: u64) -> Digest<W> {
        let root = internal_root.lanes();
        let mut digest = from_lanes(|i| root[i] ^ constant(BIND, i));
        digest.lanes_mut()[0] ^= length;
        digest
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
