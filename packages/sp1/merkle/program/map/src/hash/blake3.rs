//! BLAKE3, the hash ZisK builds its Merkle trees with. SP1 has no BLAKE3 precompile, so in a guest
//! every compression here is plain RISC-V instructions: about 1,500 of them, since RV64IM has no
//! rotate instruction.
//!
//! The compression follows the BLAKE3 specification. A digest is held as its 8 little-endian
//! words, which are also message words, so a node is one compression of its children with no
//! conversion.

use core::marker::PhantomData;

use crate::hash::{Digest, Hasher, ImmHasher};

/// Where compressions are counted. A guest has nothing to count: BLAKE3 makes no precompile calls.
pub trait Blake3Backend {
    fn note_compression() {}
}

/// The initial chaining value, which is SHA-256's initial state.
pub const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

pub const CHUNK_START: u32 = 1;
pub const CHUNK_END: u32 = 2;
pub const PARENT: u32 = 4;
pub const ROOT: u32 = 8;

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

/// The message word each round reads at each position: the schedule after 0 to 6 permutations.
const SCHEDULE: [[usize; 16]; 7] = schedule();

const fn schedule() -> [[usize; 16]; 7] {
    const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
    let mut rounds = [[0usize; 16]; 7];
    let mut i = 0;
    while i < 16 {
        rounds[0][i] = i;
        i += 1;
    }
    let mut round = 1;
    while round < 7 {
        let mut i = 0;
        while i < 16 {
            rounds[round][i] = rounds[round - 1][PERMUTATION[i]];
            i += 1;
        }
        round += 1;
    }
    rounds
}

#[inline(always)]
fn g(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(x);
    s[d] = (s[d] ^ s[a]).rotate_right(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(12);
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(y);
    s[d] = (s[d] ^ s[a]).rotate_right(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(7);
}

/// One round. `ROUND` is a constant, so every message index is too.
#[inline(always)]
fn round<const ROUND: usize>(s: &mut [u32; 16], m: &[u32; 16]) {
    let w = &SCHEDULE[ROUND];
    g(s, 0, 4, 8, 12, m[w[0]], m[w[1]]);
    g(s, 1, 5, 9, 13, m[w[2]], m[w[3]]);
    g(s, 2, 6, 10, 14, m[w[4]], m[w[5]]);
    g(s, 3, 7, 11, 15, m[w[6]], m[w[7]]);
    g(s, 0, 5, 10, 15, m[w[8]], m[w[9]]);
    g(s, 1, 6, 11, 12, m[w[10]], m[w[11]]);
    g(s, 2, 7, 8, 13, m[w[12]], m[w[13]]);
    g(s, 3, 4, 9, 14, m[w[14]], m[w[15]]);
}

/// The compression function, giving the next chaining value.
#[inline]
pub fn compress(
    cv: &[u32; 8],
    block: &[u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
) -> [u32; 8] {
    let mut s = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    round::<0>(&mut s, block);
    round::<1>(&mut s, block);
    round::<2>(&mut s, block);
    round::<3>(&mut s, block);
    round::<4>(&mut s, block);
    round::<5>(&mut s, block);
    round::<6>(&mut s, block);
    core::array::from_fn(|i| s[i] ^ s[i + 8])
}

/// BLAKE3 tree operations and byte hashing, counting compressions through the backend.
pub struct Blake3<B>(PhantomData<B>);

impl<B: Blake3Backend> Blake3<B> {
    #[inline(always)]
    fn compress(
        cv: &[u32; 8],
        block: &[u32; 16],
        counter: u64,
        block_len: u32,
        flags: u32,
    ) -> [u32; 8] {
        B::note_compression();
        compress(cv, block, counter, block_len, flags)
    }

    /// Up to 64 bytes as message words, zero-padded.
    #[inline(always)]
    fn words(block: &[u8]) -> [u32; 16] {
        let mut words = [0u32; 16];
        if block.len() == BLOCK_LEN && block.as_ptr().addr().is_multiple_of(4) {
            // SAFETY: 64 bytes from a 4-aligned start are 16 words, and any bytes are valid words.
            let aligned = unsafe { &*block.as_ptr().cast::<[u32; 16]>() };
            for (word, value) in words.iter_mut().zip(aligned) {
                *word = u32::from_le(*value);
            }
        } else {
            let mut bytes = [0u8; BLOCK_LEN];
            bytes[..block.len()].copy_from_slice(block);
            for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*chunk);
            }
        }
        words
    }

    /// The chaining value of one chunk of at most 1,024 bytes, or the root if `flags` has `ROOT`.
    fn chunk(data: &[u8], counter: u64, flags: u32) -> [u32; 8] {
        // The last block, even a full one, is the one that ends the chunk.
        let blocks = data.len().div_ceil(BLOCK_LEN).max(1);
        let (body, last) = data.split_at((blocks - 1) * BLOCK_LEN);
        let mut cv = IV;
        let mut start = CHUNK_START;
        for block in body.as_chunks::<BLOCK_LEN>().0 {
            cv = Self::compress(&cv, &Self::words(block), counter, BLOCK_LEN as u32, start);
            start = 0;
        }
        Self::compress(
            &cv,
            &Self::words(last),
            counter,
            last.len() as u32,
            start | CHUNK_END | flags,
        )
    }

    #[inline(always)]
    fn parent(left: &[u32; 8], right: &[u32; 8], flags: u32) -> [u32; 8] {
        let mut block = [0u32; 16];
        block[..8].copy_from_slice(left);
        block[8..].copy_from_slice(right);
        Self::compress(&IV, &block, 0, BLOCK_LEN as u32, PARENT | flags)
    }

    /// Standard BLAKE3 of any bytes, with the chunk tree above 1,024 bytes.
    pub fn hash_bytes(data: &[u8]) -> [u32; 8] {
        let chunks = data.len().div_ceil(CHUNK_LEN).max(1);
        if chunks == 1 {
            return Self::chunk(data, 0, ROOT);
        }
        // Chaining values of complete subtrees, merged as each chunk completes them.
        let mut stack = [[0u32; 8]; 54];
        let mut depth = 0;
        for (index, chunk) in data.chunks(CHUNK_LEN).enumerate().take(chunks - 1) {
            let mut cv = Self::chunk(chunk, index as u64, 0);
            let mut total = index as u64 + 1;
            while total & 1 == 0 {
                depth -= 1;
                cv = Self::parent(&stack[depth], &cv, 0);
                total >>= 1;
            }
            stack[depth] = cv;
            depth += 1;
        }
        let last = &data[(chunks - 1) * CHUNK_LEN..];
        let mut cv = Self::chunk(last, chunks as u64 - 1, 0);
        while depth > 1 {
            depth -= 1;
            cv = Self::parent(&stack[depth], &cv, 0);
        }
        Self::parent(&stack[0], &cv, ROOT)
    }
}

impl<B: Blake3Backend> Hasher for Blake3<B> {
    type Digest = Digest;
    const ID: u8 = 7;

    fn bytes(data: &[u8]) -> Digest {
        Digest(Self::hash_bytes(data))
    }

    /// 100 bytes, two blocks: the tag as one word, then the three digests.
    #[inline(always)]
    fn chain(prev: &Digest, tag: u32, key: &Digest, arg: &Digest) -> Digest {
        let mut first = [0u32; 16];
        first[0] = tag;
        first[1..9].copy_from_slice(&prev.0);
        first[9..].copy_from_slice(&key.0[..7]);
        let cv = Self::compress(&IV, &first, 0, BLOCK_LEN as u32, CHUNK_START);
        let mut second = [0u32; 16];
        second[0] = key.0[7];
        second[1..9].copy_from_slice(&arg.0);
        Digest(Self::compress(&cv, &second, 0, 36, CHUNK_END | ROOT))
    }

    fn export(digest: &Digest) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&digest.0) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    fn import(bytes: &[u8; 32]) -> Digest {
        let words = bytes.as_chunks::<4>().0;
        Digest(core::array::from_fn(|i| u32::from_le_bytes(words[i])))
    }
}

impl<B: Blake3Backend> ImmHasher for Blake3<B> {
    const EMPTY: Digest = Digest::ZERO;

    /// 64 bytes: one compression, as ZisK hashes its Merkle nodes.
    #[inline(always)]
    fn node(left: &Digest, right: &Digest) -> Digest {
        let mut block = [0u32; 16];
        block[..8].copy_from_slice(&left.0);
        block[8..].copy_from_slice(&right.0);
        Digest(Self::compress(
            &IV,
            &block,
            0,
            BLOCK_LEN as u32,
            CHUNK_START | CHUNK_END | ROOT,
        ))
    }

    /// 96 bytes, two compressions.
    #[inline(always)]
    fn leaf(key: &Digest, value: &Digest, next_key: &Digest) -> Digest {
        let mut first = [0u32; 16];
        first[..8].copy_from_slice(&key.0);
        first[8..].copy_from_slice(&value.0);
        let cv = Self::compress(&IV, &first, 0, BLOCK_LEN as u32, CHUNK_START);
        let mut second = [0u32; 16];
        second[..8].copy_from_slice(&next_key.0);
        Digest(Self::compress(&cv, &second, 0, 32, CHUNK_END | ROOT))
    }

    /// 40 bytes, one compression: the root, then the length as a little-endian `u64`.
    #[inline(always)]
    fn bind(internal_root: &Digest, length: u64) -> Digest {
        let mut block = [0u32; 16];
        block[..8].copy_from_slice(&internal_root.0);
        block[8] = length as u32;
        block[9] = (length >> 32) as u32;
        Digest(Self::compress(
            &IV,
            &block,
            0,
            40,
            CHUNK_START | CHUNK_END | ROOT,
        ))
    }

    /// Most significant word first, so digest order is numeric order.
    #[inline(always)]
    fn encode_sequence(sequence: u64) -> Digest {
        let mut words = [0u32; 8];
        words[6] = (sequence >> 32) as u32;
        words[7] = sequence as u32;
        Digest(words)
    }
}
