//! The hashes the indexed map can use besides SHA-256 and Poseidon2: Keccak-256, SHA3-384 and
//! SHA3-512 on the Keccak-f[1600] permutation, BLAKE3, and the no-hash baselines. Each tree
//! operation must be the standard hash of its stated layout, at the call count the reports assume.

use std::collections::BTreeSet;

use merkle_bench::software::{Native, take_counts, take_host_counts};
use merkle_map::hash::{
    Blake3, Digest, Hasher, ImmHasher, Keccak256, NoHash, PodDigest, Poseidon2, Sha2Crate,
    Sha3_384, Sha3_512, Sha256Raw,
};
use sha3::Digest as _;

type Kec = Keccak256<Native>;
type S384 = Sha3_384<Native>;
type S512 = Sha3_512<Native>;
type B3 = Blake3<Native>;

/// Lengths around every rate (136, 104 and 72 bytes), the BLAKE3 block and chunk, and the tree
/// operations' own sizes.
const LENGTHS: [usize; 41] = [
    0, 1, 7, 8, 9, 24, 31, 32, 33, 40, 48, 55, 56, 63, 64, 65, 71, 72, 73, 84, 96, 100, 103, 104,
    105, 128, 135, 136, 137, 143, 144, 145, 152, 192, 200, 207, 208, 1023, 1024, 1025, 2049,
];

fn data(length: usize, offset: usize) -> Vec<u8> {
    (0..length + offset)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
        .collect()
}

/// The bytes of a digest of any width.
fn bytes<H: Hasher>(digest: &H::Digest) -> Vec<u8> {
    H::export(digest).as_ref().to_vec()
}

/// A digest of any width from a seed, with every byte used.
fn digest<D: PodDigest>(seed: u64) -> D {
    let mut digest = D::ZERO;
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    for word in digest.words_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *word = state as u32;
    }
    digest
}

/// Checks `bytes`, every tree operation's layout, and the export round trip against a reference.
fn check_layouts<H: ImmHasher>(reference: impl Fn(&[u8]) -> Vec<u8>) {
    for length in LENGTHS {
        // Witness data is 8-aligned, other inputs need not be: both paths must agree.
        for offset in [0, 1, 4] {
            let buffer = data(length, offset);
            let input = &buffer[offset..];
            assert_eq!(
                bytes::<H>(&H::bytes(input)),
                reference(input),
                "length {length}, offset {offset}"
            );
        }
    }
    let (a, b, c): (H::Digest, H::Digest, H::Digest) = (digest(1), digest(2), digest(3));
    let cat = |parts: &[&[u8]]| parts.concat();
    let (ab, bb, cb) = (bytes::<H>(&a), bytes::<H>(&b), bytes::<H>(&c));
    assert_eq!(bytes::<H>(&H::node(&a, &b)), reference(&cat(&[&ab, &bb])));
    assert_eq!(
        bytes::<H>(&H::leaf(&a, &b, &c)),
        reference(&cat(&[&ab, &bb, &cb]))
    );
    let length = 0x0102_0304_0506_0708u64;
    assert_eq!(
        bytes::<H>(&H::bind(&a, length)),
        reference(&cat(&[&ab, &length.to_le_bytes()]))
    );
    assert_eq!(H::import(&H::export(&a)), a);
}

#[test]
fn keccak_256_is_ethereums_keccak() {
    let reference = |input: &[u8]| sha3::Keccak256::digest(input).to_vec();
    check_layouts::<Kec>(reference);
    // The empty string, as Ethereum knows it.
    assert_eq!(
        bytes::<Kec>(&Kec::bytes(b"")),
        hex("c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470")
    );
}

#[test]
fn sha3_384_is_fips_202() {
    check_layouts::<S384>(|input| sha3::Sha3_384::digest(input).to_vec());
    assert_eq!(
        bytes::<S384>(&S384::bytes(b"abc")),
        hex(
            "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25"
        )
    );
    assert_eq!(
        bytes::<S384>(&S384::bytes(b"")),
        hex(
            "0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac3713831264adb47fb6bd1e058d5f004"
        )
    );
}

#[test]
fn sha3_512_is_fips_202() {
    check_layouts::<S512>(|input| sha3::Sha3_512::digest(input).to_vec());
    assert_eq!(
        bytes::<S512>(&S512::bytes(b"abc")),
        hex(
            "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
        )
    );
    assert_eq!(
        bytes::<S512>(&S512::bytes(b"")),
        hex(
            "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26"
        )
    );
}

#[test]
fn blake3_is_standard_blake3() {
    check_layouts::<B3>(|input| blake3::hash(input).as_bytes().to_vec());
    assert_eq!(
        bytes::<B3>(&B3::bytes(b"")),
        hex("af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262")
    );
    assert_eq!(
        bytes::<B3>(&B3::bytes(b"abc")),
        hex("6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85")
    );
    // The chunk tree, past one chunk and past several.
    for length in [
        1024 * 3,
        1024 * 4 + 1,
        1024 * 7 + 500,
        1024 * 8,
        1024 * 17 + 3,
    ] {
        let input = data(length, 0);
        assert_eq!(
            bytes::<B3>(&B3::bytes(&input)),
            blake3::hash(&input).as_bytes().to_vec(),
            "length {length}"
        );
    }
}

/// The batch commitment step: the tag, then the previous commitment, the key and the argument.
/// Keccak sponges take the tag as a 64-bit lane, BLAKE3 as a 32-bit word.
#[test]
fn chain_steps_are_the_hash_of_their_layout() {
    fn check<H: Hasher>(tag_bytes: usize, reference: impl Fn(&[u8]) -> Vec<u8>) {
        let (prev, key, arg): (H::Digest, H::Digest, H::Digest) = (digest(4), digest(5), digest(6));
        for tag in [0u32, 1, 2, 0x0102_0304] {
            let mut layout = (tag as u64).to_le_bytes()[..tag_bytes].to_vec();
            layout.extend(bytes::<H>(&prev));
            layout.extend(bytes::<H>(&key));
            layout.extend(bytes::<H>(&arg));
            assert_eq!(
                bytes::<H>(&H::chain(&prev, tag, &key, &arg)),
                reference(&layout)
            );
        }
    }
    check::<Kec>(8, |input| sha3::Keccak256::digest(input).to_vec());
    check::<S384>(8, |input| sha3::Sha3_384::digest(input).to_vec());
    check::<S512>(8, |input| sha3::Sha3_512::digest(input).to_vec());
    check::<B3>(4, |input| blake3::hash(input).as_bytes().to_vec());
}

/// The calls each operation makes: Keccak-f permutations, counted as the guest's precompile calls,
/// and BLAKE3 compressions, counted on the host. The reports and the plan's estimates assume these.
#[test]
fn each_operation_makes_the_expected_calls() {
    fn calls(op: impl FnOnce()) -> u64 {
        take_counts();
        take_host_counts();
        op();
        let counts = take_counts();
        let host = take_host_counts();
        assert_eq!(
            (counts.sha_extend, counts.sha_compress, counts.poseidon2),
            (0, 0, 0)
        );
        counts.keccak_permute + host.blake3_compress
    }
    fn check<H: ImmHasher>(expected: [u64; 6]) {
        let (a, b, c): (H::Digest, H::Digest, H::Digest) = (digest(7), digest(8), digest(9));
        let actual = [
            calls(|| {
                H::node(&a, &b);
            }),
            calls(|| {
                H::leaf(&a, &b, &c);
            }),
            calls(|| {
                H::bind(&a, 5);
            }),
            calls(|| {
                H::chain(&a, 1, &b, &c);
            }),
            calls(|| {
                H::bytes(&data(84, 0));
            }),
            calls(|| {
                H::bytes(&data(24, 0));
            }),
        ];
        assert_eq!(
            actual, expected,
            "node, leaf, bind, chain, an 84-byte key, a 24-byte value"
        );
    }
    check::<Kec>([1, 1, 1, 1, 1, 1]);
    check::<S384>([1, 2, 1, 2, 1, 1]);
    // 72 bytes fill SHA3-512's rate, so binding the length takes a second permutation.
    check::<S512>([2, 3, 2, 3, 2, 1]);
    check::<B3>([1, 2, 1, 2, 2, 1]);
    check::<NoHash<8>>([0; 6]);
    check::<NoHash<12>>([0; 6]);
    check::<NoHash<16>>([0; 6]);
}

/// Bytes of any length on the Keccak sponges: one permutation per full rate, plus one.
#[test]
fn keccak_sponges_permute_once_per_rate() {
    fn check<H: Hasher>(rate: usize) {
        for length in LENGTHS {
            take_counts();
            H::bytes(&data(length, 0));
            assert_eq!(
                take_counts().keccak_permute,
                (length / rate + 1) as u64,
                "length {length} at rate {rate}"
            );
        }
    }
    check::<Kec>(136);
    check::<S384>(104);
    check::<S512>(72);
}

/// The baselines are not hashes, but a changed input must still change the output, and the
/// arguments of an operation must not be interchangeable.
#[test]
fn baselines_change_with_every_input() {
    fn check<const W: usize>()
    where
        Digest<W>: PodDigest,
    {
        let (a, b, c): (Digest<W>, Digest<W>, Digest<W>) = (digest(10), digest(11), digest(12));
        assert_ne!(NoHash::<W>::node(&a, &b), NoHash::<W>::node(&b, &a));
        assert_ne!(NoHash::<W>::leaf(&a, &b, &c), NoHash::<W>::leaf(&b, &a, &c));
        assert_ne!(NoHash::<W>::leaf(&a, &b, &c), NoHash::<W>::leaf(&a, &c, &b));
        assert_ne!(
            NoHash::<W>::chain(&a, 1, &b, &c),
            NoHash::<W>::chain(&b, 1, &a, &c)
        );
        assert_ne!(
            NoHash::<W>::chain(&a, 1, &b, &c),
            NoHash::<W>::chain(&a, 2, &b, &c)
        );
        for bit in 0..W * 32 {
            let mut flipped = a;
            flipped.words_mut()[bit / 32] ^= 1 << (bit % 32);
            assert_ne!(NoHash::<W>::node(&flipped, &b), NoHash::<W>::node(&a, &b));
            assert_ne!(NoHash::<W>::node(&b, &flipped), NoHash::<W>::node(&b, &a));
            assert_ne!(
                NoHash::<W>::leaf(&flipped, &b, &c),
                NoHash::<W>::leaf(&a, &b, &c)
            );
            assert_ne!(
                NoHash::<W>::leaf(&b, &flipped, &c),
                NoHash::<W>::leaf(&b, &a, &c)
            );
            assert_ne!(
                NoHash::<W>::leaf(&b, &c, &flipped),
                NoHash::<W>::leaf(&b, &c, &a)
            );
            assert_ne!(NoHash::<W>::bind(&flipped, 3), NoHash::<W>::bind(&a, 3));
            assert_ne!(
                NoHash::<W>::chain(&flipped, 1, &b, &c),
                NoHash::<W>::chain(&a, 1, &b, &c)
            );
        }
        for bit in 0..64 {
            assert_ne!(
                NoHash::<W>::bind(&a, 3 ^ (1 << bit)),
                NoHash::<W>::bind(&a, 3)
            );
        }
        let input = data(100, 0);
        for byte in 0..input.len() {
            let mut changed = input.clone();
            changed[byte] ^= 0x40;
            assert_ne!(
                NoHash::<W>::bytes(&changed),
                NoHash::<W>::bytes(&input),
                "byte {byte}"
            );
        }
        assert_ne!(NoHash::<W>::bytes(&input[..99]), NoHash::<W>::bytes(&input));

        // A map of only the zero leaf, under absent subtrees: no level may look absent.
        let mut spine = NoHash::<W>::leaf(&Digest::ZERO, &Digest::ZERO, &Digest::ZERO);
        for level in 0..64 {
            assert_ne!(spine, NoHash::<W>::EMPTY, "level {level}");
            spine = NoHash::<W>::node(&spine, &NoHash::<W>::EMPTY);
        }
    }
    check::<8>();
    check::<12>();
    check::<16>();
}

/// Keys hashed from short sequential preimages, as 8-byte keys are, must sort as randomly with a
/// baseline as with a hash. Otherwise a batch of new keys would land next to each other, touch a
/// handful of old leaves and walk far less of the tree than a hashed batch does.
#[test]
fn baseline_keys_sort_like_hashed_keys() {
    fn distinct_low_leaves<H: Hasher>() -> usize {
        let key = |sequence: u64| H::bytes(&sequence.to_le_bytes());
        let old: BTreeSet<H::Digest> = (1..=10_000).map(key).collect();
        let lows: BTreeSet<&H::Digest> = (10_001..=10_100)
            .filter_map(|sequence| old.range(..key(sequence)).next_back())
            .collect();
        lows.len()
    }
    for (name, distinct) in [
        ("baseline", distinct_low_leaves::<NoHash<8>>()),
        ("baseline48", distinct_low_leaves::<NoHash<12>>()),
        ("baseline64", distinct_low_leaves::<NoHash<16>>()),
        ("keccak256", distinct_low_leaves::<Kec>()),
    ] {
        // About 99.5 of 100 for random keys among 10,000; a few if order were kept.
        assert!(
            distinct >= 90,
            "{name}: only {distinct} distinct low leaves"
        );
    }
}

#[test]
fn every_hash_has_its_own_id() {
    let ids = [
        Sha256Raw::<Native>::ID,
        Sha2Crate::<Native>::ID,
        Poseidon2::<Native>::ID,
        Kec::ID,
        S384::ID,
        S512::ID,
        B3::ID,
        NoHash::<8>::ID,
        NoHash::<12>::ID,
        NoHash::<16>::ID,
    ];
    for (i, id) in ids.iter().enumerate() {
        assert!(!ids[..i].contains(id), "{id} repeats");
    }
}

/// Append-only keys are sequence numbers, and the map keeps keys in digest order, so the encoding
/// must keep numeric order at every width.
#[test]
fn sequence_keys_keep_their_order() {
    fn check<H: ImmHasher>() {
        let sequences = [
            0u64,
            1,
            2,
            255,
            256,
            u32::MAX as u64,
            1 << 32,
            (1 << 32) + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        for pair in sequences.windows(2) {
            assert!(H::encode_sequence(pair[0]) < H::encode_sequence(pair[1]));
        }
    }
    check::<Kec>();
    check::<S384>();
    check::<S512>();
    check::<B3>();
    check::<NoHash<8>>();
    check::<NoHash<12>>();
    check::<NoHash<16>>();
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}
