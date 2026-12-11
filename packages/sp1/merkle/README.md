# Merkle maps in SP1: adding and changing many records

Measures what it costs to prove a batch of records going into a real Merkle map inside SP1 6.10: an
indexed Merkle map and a Jellyfish tree, each with SHA-256 and Poseidon2. The indexed map's batch
engine also runs Keccak-256, SHA3-384, SHA3-512 and BLAKE3, and a no-hash baseline at each digest
width. Where `../hash` measures single hash calls, this measures whole state transitions: reading
the witness, deriving keys and values, verifying the old state, computing the new root and
committing the result.

## Requirements

Docker, `protoc` and stable Rust. Guests build inside SP1's Docker image, so no local SP1 toolchain
is needed. The first build pulls the image and takes several minutes.

## Usage

```sh
# All tests but the two that run the real prover. The guests build once.
cargo test --release

# One point: a batch of 100 new records on a state of 100,000, with a core proof
cargo run --release -- one --arm imm_batch_poseidon2 --workload insert -k 100 --state 100000 --mode core

# A named list of measurements. Anything already in results/runs.jsonl is skipped.
cargo run --release -- run execute
cargo run --release -- run r1

# Every hash in the indexed map's batch engine, against the no-hash baselines
cargo run --release -- run hashes-quick

# Tables from the recorded runs
cargo run --release -- report

# Forty consecutive blocks on one growing state, chaining their roots, without proofs
cargo run --release -- consecutive
```

`--mode execute` runs the guest with no proof and is the default for `one`. It gives exact gas,
instructions and hash calls, and checks the guest against the host.

| Round | What it measures | Rough time on a busy M2 Max with 32 GiB |
|---|---|---|
| `execute` | Every arm, batch size and option, without proofs | Twenty minutes |
| `deep` | Jellyfish arms but the Poseidon2 sponge, on 10 million records, without proofs. The state takes about 15 GB | Ten minutes |
| `r1` | Core proofs at 100 records, the original arms but the two through the `sha2` crate, plus one insert through it at height 16 | Half an hour |
| `r1s` | The same for the two arms through the `sha2` crate | Twenty minutes |
| `r2a` | Core proofs at 1,000 records, the four original batch arms and chained Poseidon2 | An hour |
| `r2b` | Core proofs at 1,000 records, stock arms but the Poseidon2 sponge, with only updates through `sha2`, and chained SHA-256 | About three hours |
| `r3` | Core proofs at 10,000 records, Poseidon2 batch arms and chained Poseidon2 updates | Two hours |
| `r3s` | Core proofs at 10,000 records, batch SHA-256 arms and chained Poseidon2 inserts | About four and a half hours |
| `r4` | Mixed batches and sequential keys | An hour |
| `r5` | Poseidon2 batch arms with a SHA-256 batch commitment | Ten minutes |
| `compressed` | Compressed proofs at a range of shard counts | One to two hours |
| `hashes-quick` | The indexed map's batch engine with each hash and each no-hash baseline: inserts and updates executed at 100, 1,000 and 10,000 records, and core proofs at 100 | Half an hour |
| `hashes` | `hashes-quick`, then core proofs at 1,000 records and compressed proofs of 100 inserts | About three hours |

A proof is stopped when it takes three times what a time model predicts, up to four hours, or, on
macOS, when it needs more than 1.75 times the machine's memory. A stopped run counts as a result
until a longer limit of that kind applies. A proof stopped for time while other processes used more
than half the cores is tried again, since the load alone can stretch a proof that far. A failed run
is tried again. So is any run whose guest has changed, or a proof made under other prover settings.

## Memory

A proof's peak footprint counts what the system has compressed or swapped, so it can be far above resident
memory. At SP1's default settings it was about 11 GiB plus 43 GiB per billion cells, up to about 1.3 billion
cells. So on a 32 GiB Mac the stop above ends a default proof at about 1 billion cells, and every round from
`r1` up but `r5` has points near or above that. Without that stop, macOS killed proofs of about 1.5 billion cells and
more, and first ended background processes across the machine.

Fewer provers and shorter queues avoid that. On such a machine, set these before any round of proofs:

```sh
export SP1_WORKER_NUM_CORE_WORKERS=1 SP1_WORKER_CORE_BUFFER_SIZE=1
export SP1_WORKER_NUM_SPLICING_WORKERS=1 SP1_WORKER_SPLICING_BUFFER_SIZE=1
```

One core worker kept proofs of 1.4 to 13.2 billion cells to 34 to 39 GiB. Two kept most proofs of up
to 3.2 billion cells to 47 to 56 GiB, and reached the stop on four. Time per cell did not measurably
change between these settings on a busy machine.

The settings are recorded with each run, and `report` shows the worker count. A proof made under other
settings is another row, so `run` proves it again.

## Maps and witnesses

Each arm is one guest. The last seven compare hashes in the indexed map's batch engine. The
`execute`, `hashes-quick` and `hashes` rounds measure them, and the other rounds cover the 11
original arms above them.

| Arm | Map | Witness | Hash path |
|---|---|---|---|
| `imm_chained_sha2` | Indexed | One proof per record, Borsh | `sha2` crate |
| `imm_chained_sha256` | Indexed | One proof per record, Borsh | Raw SHA-256 calls |
| `imm_chained_poseidon2` | Indexed | One proof per record, Borsh | Field-native Poseidon2 |
| `imm_batch_sha256` | Indexed | One deduplicated witness, flat | Raw SHA-256 calls |
| `imm_batch_poseidon2` | Indexed | One deduplicated witness, flat | Field-native Poseidon2 |
| `jmt_stock_sha2` | Jellyfish | `jmt` update proofs, Borsh | `sha2` crate |
| `jmt_stock_sha256` | Jellyfish | `jmt` update proofs, Borsh | Raw SHA-256 behind the byte stream |
| `jmt_stock_poseidon2_sponge` | Jellyfish | `jmt` update proofs, Borsh | SP1's Poseidon2 byte sponge |
| `jmt_stock_poseidon2_node` | Jellyfish | `jmt` update proofs, Borsh | Field-native Poseidon2 nodes |
| `jmt_batch_sha256` | Jellyfish | One deduplicated witness, flat | Raw SHA-256 calls |
| `jmt_batch_poseidon2` | Jellyfish | One deduplicated witness, flat | Field-native Poseidon2 |
| `imm_batch_keccak256` | Indexed | One deduplicated witness, flat | Keccak-256, raw Keccak-f calls |
| `imm_batch_sha3_384` | Indexed | One deduplicated witness, flat | SHA3-384 with 48-byte digests, raw Keccak-f calls |
| `imm_batch_sha3_512` | Indexed | One deduplicated witness, flat | SHA3-512 with 64-byte digests, raw Keccak-f calls |
| `imm_batch_blake3` | Indexed | One deduplicated witness, flat | BLAKE3 as plain RISC-V: SP1 has no BLAKE3 precompile |
| `imm_batch_baseline` | Indexed | One deduplicated witness, flat | No hash, 32-byte digests |
| `imm_batch_baseline48` | Indexed | One deduplicated witness, flat | No hash, 48-byte digests |
| `imm_batch_baseline64` | Indexed | One deduplicated witness, flat | No hash, 64-byte digests |

Roots are the same across a map's SHA-256 arms, and the same across its Poseidon2 node arms. The
indexed map's SHA-256 roots also match the crate it was adapted from, and the Jellyfish batch arms
reproduce `jmt`'s roots.

Keccak-256 is Ethereum's hash today, and SHA3-384 is where Ethereum plans to go
([post](https://x.com/VitalikButerin/status/2130830849767829834)). SHA3-384 keeps its full 48-byte
digest here, and SHA3-512 its 64 bytes, so their nodes are 96 and 128 bytes. All three are FIPS 202
sponges on SP1's single Keccak-f[1600] precompile, and differ only in rate, padding and digest size.
BLAKE3 is the hash ZisK uses: a node is one compression of its two children, which is standard BLAKE3
of 64 bytes. The Poseidon2 arms use SP1's own permutation, KoalaBear with width 16, and the node
compression SP1 commits with, `Trunc8(P(left || right))`.

The no-hash baselines run the same batch engine with each hash replaced by a cheap mix of lanes, at
each digest width. They prove nothing about the state. Their keys still sort as randomly as hashed
keys do, so a batch walks as much of the tree. A baseline measures what a batch costs besides
hashing, plus its own mix, two to four instructions per lane for each tree operation. So subtracting
one leaves a hash's cost less that mix. The mix is the same for every hash of a width, and small
next to a SHA-256, Keccak-f or BLAKE3 call, but not next to a Poseidon2 call, whose net cost comes
out low.

The maps are generic through three traits in `program/map/src/hash.rs`. A byte-stream trait would
lose the cheap paths, because a raw SHA-256 node shares one message schedule, and a Poseidon2 node is
one permutation of 16 field elements. So the traits work at the level of tree operations. The indexed
map is also generic over its digest width, 32, 48 or 64 bytes. Two more traits, `KeccakBackend` and
`Blake3Backend`, let the same hash code call the precompile in a guest and count calls on the host.

The indexed map is adapted from `crates/indexed-merkle-map` in
[SilvanaOne/silvana](https://github.com/SilvanaOne/silvana) (Apache-2.0). The module notice in
`program/map/src/imm/mod.rs` lists what changed.

## Records and workloads

A record is a key preimage and a payload. A guest derives the key and value digests with the hash
under test, verifies the old state, applies the change and computes the new root itself. So every
write comes from a verified read, and the host only supplies a witness.

| Workload | Records |
|---|---|
| `insert` | New records with hashed keys |
| `update` | Changes to existing records, each key once, spread uniformly |
| `mixed` | 80% changes with Zipf hot keys, so some keys repeat, and 20% new records |
| `append` | New records with sequential keys, on a state of sequential keys, like a journal. The indexed map uses the sequence number as its key. Jellyfish hashes it, so there this is an insert with a short key |

The defaults are an 84-byte key preimage and a 24-byte payload (a `u128` amount and a `u64` nonce).
These are assumptions, as are the proportions in `mixed`. Change them with `--key-size` and
`--value-size`.

Every guest commits 56 bytes and three digests, so 152 bytes with 32-byte digests, 200 with 48 and
248 with 64: the versions, the settings the witness chose (flags, record sizes and any measurement
stop point), the tree height and lengths where the map has them, the old and new roots, and a
commitment to the batch's records in order. SP1 hashes them with SHA-256 inside the guest, in 3, 4
or 5 blocks. A verifier has to require a zero stop point and pin the height, flags and sizes it
expects: a guest can only commit them.

The batch commitment uses the map's own hash. With `--external-batch-hash`, Poseidon2 arms instead
commit the same SHA-256 chain as the SHA-256 arms, which anyone can recompute from the records. The
other hashes can already be recomputed outside the proof, so the option changes nothing for them.

## What is checked

Before a proof starts, each run executes the guest and fails unless the exit code is 0, the public
values equal the host's, and the counts of each hash precompile equal what the same engine counted on
the host. That last check catches a precompile patch that was silently dropped. Each proof is then
verified, and verification must reject changed public values and another program's verifying key.

`cargo test --release` runs:

- the adapted map against the original crate, on edge keys and random operations
- the indexed map against a plain ordered map, and each map's engines against each other, including
  sub-batches on the indexed map and consecutive batches on both
- the Jellyfish batch arms and `jmt` against an independent definition of the tree
- tampered witnesses, which every engine must reject, on the host and in the guests
- Keccak-256, SHA3-384, SHA3-512 and BLAKE3 against the `sha3` and `blake3` crates, around every rate
  and chunk boundary and for every tree operation, and the calls each operation makes
- the baselines' mixing: every argument and bit changes the output, and no path reaches the empty
  digest
- the witnesses and public values of the 11 original arms, pinned so a change to shared code cannot
  change them unnoticed

`cargo test --release -- --ignored` runs only the tests of the real prover, which takes about twelve
minutes: the guests that call raw SHA-256 or Keccak-f, BLAKE3 and a 64-byte baseline must prove and
verify, and a non-canonical Poseidon2 element must not give a proof that verifies. Execution alone
cannot show either.

## Reading the results

| Column | Meaning |
|---|---|
| gas/rec | SP1's gas estimate per record, deterministic |
| instr/rec | RISC-V instructions per record, deterministic. Precompile rows are extra |
| dw | Digest width in bytes: 32, or 48 for SHA3-384 and 64 for SHA3-512 and their baselines |
| sha c/rec, p2/rec, kp/rec | SHA-256 compressions, Poseidon2 permutations and Keccak-f permutations per record, deterministic and checked against the executor |
| b3/rec | BLAKE3 compressions per record, counted on the host only, since BLAKE3 has no precompile |
| wit B/rec | Witness bytes per record. Each 8-byte word costs about 1,044 trace cells |
| native ms | The same engine on the host, for the whole batch, including all checks |
| prove s | Wall clock of the proof, on a machine that may be busy |
| cells/rec | Main trace area per record, from a core proof, deterministic |
| us/gas | Proving time per unit of gas, on a machine that may be busy |
| RSS | Peak resident memory. It falls when the system compresses or swaps the process, so it is not what a proof needs |
| peak | Peak physical footprint, including what was compressed or swapped. This is what a proof needs (macOS only) |
| swap+, other cores | What the machine was doing during the proof. Distrust times where these are high |
| settings | What sets a run apart from the standard one of its arm: core workers, stop point, blocks, sizes, options |

Compare across arms and hashes on cells. Gas compares runs within one arm: cells per gas runs from
48 to 73 between arms from 100 records up, so a run that was only executed needs its arm's ratio
from a proved run of similar size. Small time differences are noise on a busy machine. Every proof
has a fixed floor, about 15 s for core and 50 s for compressed with one worker, so per-record
times mean little until a batch is well above it.

Three tables follow the runs: where each proof's cells go, by kind of chip, then two more. **Net of
the no-hash baseline** takes the baseline of the same digest width at the same point from each hash
arm, which leaves what the hash adds: gas, instructions and cells per record, gas and cells per hash
call, and shards and prove time for the whole batch. Per-call figures need at least one hash call
per record, so they are left out at `stop=decode`, which on these arms makes only a call or two in
all. BLAKE3 and the baselines have no hash chip, so the chips table shows BLAKE3's work in the
instruction and memory chips, and only these net cells compare it with the others. **Outside the
prover** shows the indexed map's batch arms on the host, from execute runs: building the state,
applying the batch without proofs, writing the witness, and running the guest's engine natively and
in the executor.

The stop points give the cost of each phase by difference. On chained, stock and Jellyfish batch arms,
`stop=derive` is after deriving keys and the batch commitment, and `stop=decode` is after that and
decoding the witness. On `imm_batch_*` the order differs: `stop=decode` comes first and has done almost
nothing, and `stop=derive` also hashes every touched leaf. So there, deriving and old leaves are
`stop=derive` minus `stop=decode`, and the walk is the full run minus `stop=derive`. Decoding also means
different things by format: on stock arms it includes the sort, the Borsh decode, the guard and hashing
old values, and on Jellyfish batch arms it is only the sort.

The height rows on batch arms mix height and fill. Batches share more of each path on a small state, so
compare a small state at heights 16, 21 and 26 to see the height alone.

Delete `data/witness` after changing the code that builds records or witnesses, because witnesses are
reused by name. A recorded run only counts for the same guest, witness and prover settings.

A change to shared map code changes every guest, so it makes all earlier proofs stale. `report
--earlier-builds` lists an earlier proof again, marked `earlier build`, when the current guest
executed the same point with the same witness and exactly the same instructions, gas, opcode counts
and hash calls. Proving cost follows from these, so such a proof need not be redone to be compared.
That only holds within one SP1 release, which the twin check cannot see, so runs record their
release and only proofs by the current one are listed, never failed attempts. Runs from before
releases were recorded count as SP1 6.10.0, which this package has pinned from the start.

## Results

These are from the `hashes` round, measured in December 2026 with SP1 6.10.0 and one core worker, on
an M2 Max with 32 GiB that was also running other work. Batches go into the standard state of
1,000,000 records at height 26, with the default record sizes. Arms are `imm_batch_` and the name in
the first column, and vs Keccak-256 is the ratio of cells per record. Cells, gas and hash calls are
deterministic. Each time is a single run, so compare hashes on cells.

### A batch of 1,000 records

Inserts, with core proofs. Calls are SHA-256 compressions, Poseidon2 or Keccak-f permutations, or
BLAKE3 compressions counted on the host. Net columns subtract the baseline of the same digest width
at the same point, which leaves what the hash adds. Host µs is the guest's engine run natively.

| Arm | Digest | Hash calls/rec | Gas/rec | Cells/rec | vs Keccak-256 | Net cells/rec | Net cells/call | Shards | Prove s | Host µs/rec |
|---|---|---|---|---|---|---|---|---|---|---|
| `baseline` | 32 B | 0 | 4,053 | 268,829 | 0.09 |  |  | 2 | 64.6 | 0.19 |
| `poseidon2` | 32 B | 40.2 | 4,891 | 308,861 | 0.11 | 40,033 | 996 | 2 | 67.8 | 34.93 |
| `sha256` | 32 B | 53.3 | 30,522 | 1,480,492 | 0.50 | 1,211,663 | 22,722 | 6 | 371.9 | 1.85 |
| `blake3` | 32 B | 32.3 | 48,592 | 2,573,855 | 0.88 | 2,305,027 | 71,438 | 8 | 631.3 | 2.45 |
| `keccak256` | 32 B | 27.2 | 45,138 | 2,935,586 | 1.00 | 2,666,757 | 97,949 | 9 | 556.3 | 4.50 |
| `baseline48` | 48 B | 0 | 5,242 | 352,290 | 0.12 |  |  | 2 | 83.5 | 0.22 |
| `sha3_384` | 48 B | 31.2 | 51,976 | 3,397,321 | 1.16 | 3,045,030 | 97,447 | 10 | 613.6 | 5.18 |
| `baseline64` | 64 B | 0 | 6,408 | 434,226 | 0.15 |  |  | 2 | 96.9 | 0.23 |
| `sha3_512` | 64 B | 57.4 | 91,255 | 5,937,677 | 2.02 | 5,503,451 | 95,952 | 16 | 1,130.1 | 9.19 |

Updates, with core proofs:

| Arm | Digest | Hash calls/rec | Gas/rec | Cells/rec | vs Keccak-256 | Net cells/rec | Net cells/call | Shards | Prove s | Host µs/rec |
|---|---|---|---|---|---|---|---|---|---|---|
| `baseline` | 32 B | 0 | 4,093 | 265,401 | 0.09 |  |  | 2 | 60.9 | 0.21 |
| `poseidon2` | 32 B | 40.2 | 4,922 | 304,873 | 0.10 | 39,472 | 982 | 2 | 69.9 | 34.94 |
| `sha256` | 32 B | 51.4 | 30,001 | 1,447,779 | 0.49 | 1,182,378 | 23,017 | 6 | 364.1 | 1.76 |
| `blake3` | 32 B | 31.2 | 47,143 | 2,490,251 | 0.85 | 2,224,850 | 71,341 | 8 | 634.9 | 2.34 |
| `keccak256` | 32 B | 27.2 | 45,249 | 2,929,578 | 1.00 | 2,664,177 | 97,998 | 9 | 576.2 | 4.43 |
| `baseline48` | 48 B | 0 | 5,141 | 337,276 | 0.12 |  |  | 2 | 77.6 | 0.24 |
| `sha3_384` | 48 B | 30.2 | 50,442 | 3,278,731 | 1.12 | 2,941,455 | 97,444 | 10 | 598.3 | 5.02 |
| `baseline64` | 64 B | 0 | 6,199 | 409,699 | 0.14 |  |  | 2 | 89.8 | 0.25 |
| `sha3_512` | 64 B | 54.4 | 86,798 | 5,630,408 | 1.92 | 5,220,709 | 96,018 | 16 | 1,055.7 | 8.71 |

### A batch of 100 records

Inserts, with core and compressed proofs. At this size the fixed floor, about 15 s for core and 50 s
for compressed, is most of the time of the baselines and Poseidon2.

| Arm | Cells/rec | vs Keccak-256 | Shards | Core prove s | Compressed prove s |
|---|---|---|---|---|---|
| `baseline` | 362,838 | 0.10 | 2 | 22.6 | 56.9 |
| `poseidon2` | 406,387 | 0.11 | 2 | 22.6 | 59.4 |
| `sha256` | 1,846,917 | 0.50 | 2 | 50.4 | 81.0 |
| `blake3` | 3,119,986 | 0.84 | 2 | 84.5 | 116.5 |
| `keccak256` | 3,701,759 | 1.00 | 3 | 83.2 | 124.6 |
| `baseline48` | 466,230 | 0.13 | 2 | 25.4 | 60.5 |
| `sha3_384` | 4,188,255 | 1.13 | 3 | 97.6 | 131.2 |
| `baseline64` | 568,497 | 0.15 | 2 | 27.5 | 63.7 |
| `sha3_512` | 7,378,289 | 1.99 | 4 | 154.2 | 198.6 |

### Batch size

Hash calls and gas per record for inserts, executed without proofs. Both fall as a batch grows,
because its records share more of their paths.

| Arm | Calls/rec at 100 | Gas/rec at 100 | Calls/rec at 1,000 | Gas/rec at 1,000 | Calls/rec at 10,000 | Gas/rec at 10,000 |
|---|---|---|---|---|---|---|
| `baseline` | 0 | 4,962 | 0 | 4,053 | 0 | 3,279 |
| `poseidon2` | 46.8 | 5,845 | 40.2 | 4,891 | 33.4 | 4,044 |
| `sha256` | 67.1 | 37,900 | 53.3 | 30,522 | 39.9 | 23,489 |
| `blake3` | 39.0 | 58,714 | 32.3 | 48,592 | 25.5 | 38,519 |
| `keccak256` | 34.2 | 56,563 | 27.2 | 45,138 | 20.5 | 34,201 |
| `baseline48` | 0 | 6,418 | 0 | 5,242 | 0 | 4,254 |
| `sha3_384` | 38.4 | 63,860 | 31.2 | 51,976 | 24.4 | 40,807 |
| `baseline64` | 0 | 7,854 | 0 | 6,408 | 0 | 5,229 |
| `sha3_512` | 71.1 | 113,205 | 57.4 | 91,255 | 43.9 | 70,065 |

### Outside the prover

Inserts, from execute runs. The state build makes the 1,000,000-record map from scratch. Native is
the guest's engine on the host, on one thread, and executor is SP1's executor running the guest. The
baselines' host times are under a microsecond per record and vary between runs.

| Arm | State build s | Native µs/rec at 100 | at 1,000 | at 10,000 | Executor µs/rec at 100 | at 1,000 | at 10,000 |
|---|---|---|---|---|---|---|---|
| `baseline` | 0.4 | 0.37 | 0.19 | 0.15 | 183 | 96 | 73 |
| `poseidon2` | 10.2 | 42.29 | 34.93 | 31.41 | 261 | 168 | 135 |
| `sha256` | 0.6 | 2.74 | 1.85 | 1.40 | 466 | 349 | 308 |
| `blake3` | 0.8 | 3.08 | 2.45 | 1.97 | 1,283 | 988 | 858 |
| `keccak256` | 1.0 | 5.76 | 4.50 | 3.37 | 364 | 253 | 195 |
| `baseline48` | 0.4 | 0.39 | 0.22 | 0.23 | 211 | 132 | 98 |
| `sha3_384` | 1.2 | 6.53 | 5.18 | 4.01 | 444 | 314 | 232 |
| `baseline64` | 0.4 | 0.41 | 0.23 | 0.28 | 244 | 148 | 114 |
| `sha3_512` | 1.8 | 12.01 | 9.19 | 7.21 | 577 | 424 | 360 |

### Findings

- **In cells per record the hashes rank Poseidon2, SHA-256, BLAKE3, Keccak-256, SHA3-384 and
  SHA3-512.** Against Keccak-256, over inserts and updates at 100 and 1,000 records: Poseidon2 0.10
  to 0.11×, SHA-256 0.49 to 0.50×, BLAKE3 0.83 to 0.88×, SHA3-384 1.10 to 1.16× and SHA3-512 1.92 to
  2.02×.
- **SHA3-384 costs 10 to 16% more cells than Keccak-256.** At 1,000 inserts, 18% of the increase is
  its 48-byte digest, which the baselines show without hashing. The rest is 4 more Keccak-f per
  insert and 3 per update. At SHA3-384's 104-byte rate, a 144-byte leaf and the 152-byte step of the
  batch commitment take two permutations, against one for Keccak-256, while a 96-byte node takes
  one, like Keccak-256's 64-byte node. Gas is 1.09 to 1.15× (1.15 to 1.19× at 10,000 records), core
  prove time 1.04 to 1.17×, the compressed proof of 100 inserts 1.05×, and the native engine 1.13 to
  1.15× (1.18 to 1.19× at 10,000). The witness grows from 515 to 709 bytes per record at 1,000
  inserts.
- **SHA3-512 costs about twice Keccak-256: 1.92 to 2.02× the cells.** At its 72-byte rate a 128-byte
  node takes two permutations and a 192-byte leaf three, and carrying 64-byte digests adds 165,000
  cells per record by itself. Its compressed proof of 100 inserts is 1.59×.
- **A Keccak-f permutation costs the same in all three Keccak hashes: 95,751 to 97,998 net cells.**
  A SHA-256 compression costs 22,117 to 23,017, and a BLAKE3 compression 70,660 to 71,438, about
  1,400 instructions. Poseidon2's 931 to 996 per permutation is low, because of the baseline's mix
  described above.
- **BLAKE3 has 12 to 17% fewer cells than Keccak-256, but no faster core proofs.** Its core proofs
  took 1.02 to 1.13× Keccak-256's time, and its compressed proof of 100 inserts 0.93×. At 1,000
  records its cells proved at 245 to 255 s per billion, like SHA-256's 251 to 252, against 181 to
  197 for the Keccak hashes. None of this measures BLAKE3 in a zkVM with a BLAKE3 precompile.
- **Without hashing, the map is most of Poseidon2's cost and little of the others'.** At 1,000
  inserts the 32-byte baseline is 87% of Poseidon2's cells, 18% of SHA-256's and 9% of Keccak-256's,
  and the 48- and 64-byte baselines are 10% of SHA3-384's and 7% of SHA3-512's. Wider digests cost
  more even without hashing: 1.25 to 1.31× the 32-byte baseline at 48 bytes and 1.51 to 1.62× at 64.
- **Outside the prover, Poseidon2 is the slowest by far.** At 1,000 inserts the guest's engine takes
  34.93 µs per record natively, against 1.85 for SHA-256, 2.45 for BLAKE3, 4.50 for Keccak-256, 5.18
  for SHA3-384 and 9.19 for SHA3-512, and the 1,000,000-record state takes 10.2 s to build, against
  0.6 to 1.8 s. On the M2 Max, SHA-256 and Keccak-f use the ARMv8 SHA-2 and SHA-3 instructions,
  BLAKE3 a portable compression and Poseidon2 a scalar permutation.
- **Proofs.** Compressed proofs are 1.27 MB and verify in about 36 ms for every hash. Core proofs of
  1,000 inserts run from 2.9 MB and 87 ms to verify for the baseline to 24.7 MB and 853 ms for
  SHA3-512.

## A trap in SP1 6.10

SP1's prover only includes memory that a CPU load or store touched, or that is in the program's image.
A precompile's own reads and writes do not count. So a message schedule on stack the CPU never touched,
with words 16 to 63 left for `sha256_extend` to write, executes normally with exact counts and then gives
a proof that fails verification with `global cumulative sum is not zero`. The guests that call raw SHA-256
build every schedule in one static, which is in the image and costs nothing per block. Zeroing a schedule per block
also works, but costs 48 more stores. The Keccak guests start every hash from a state the CPU has
zeroed, so all 25 lanes are stored before the first permutation reads them.

## Limits

- Poseidon2 arms rank proving cost only. Nothing outside the proof can verify a Poseidon2 root here.
- A Poseidon2 node has no domain tag, and its permutation can be inverted, so anyone can open any digest
  as a node with unchosen children. Leaves are safe against this: a Jellyfish leaf is the second half of
  the last state, and the indexed map's depth is fixed by a height the verifier has to pin.
- Deletes are not implemented. The Poseidon2 node path would need a node tag or a feed-forward before
  it could safely support them.
- `append` prices sequential keys. It does not enforce them: a verifier checks the records it commits to.
- Keccak-256, SHA3-384, SHA3-512, BLAKE3 and the baselines run only in the indexed map's batch
  engine. `jmt` fixes its hashes at 32 bytes, so the Jellyfish tree cannot carry the full SHA3-384 or
  SHA3-512 digests.
- The baselines prove nothing about the state: anyone can forge a path through their mix.
- The `hashes` rounds prove at 100 and 1,000 records, not 10,000. Scaled from their 1,000-record
  proofs by the gas executed at 10,000 records and by time per cell, the 18 core proofs at 10,000
  would be about 270 billion cells and take about 15 hours with one worker, likely a little more.
  The SHA3-512 insert batch alone would be about 46 billion cells and 2.4 hours.
- Reads without writes, real contract execution, and Groth16 or PLONK wrapping are not measured.
- macOS uses SP1's portable executor, so times are not comparable with x86-64 Linux.
