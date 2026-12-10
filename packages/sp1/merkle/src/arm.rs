//! The guests, and how the host runs the same engine.

use clap::ValueEnum;
use merkle_map::{
    hash::{
        Blake3, Keccak256, NoHash, PodDigest, Poseidon2, Sha2Crate, Sha3_384, Sha3_512, Sha256Raw,
    },
    imm,
    jellyfish::{
        self,
        hashers::{PoseidonNode, PoseidonSponge, Sha2Counted, Sha256Stream},
        stock,
    },
    record::PublicValues,
};
use serde::{Deserialize, Serialize};
use sp1_sdk::{Elf, include_elf};

use crate::software::Native;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    ImmChainedSha2,
    ImmChainedSha256,
    ImmChainedPoseidon2,
    ImmBatchSha256,
    ImmBatchPoseidon2,
    JmtStockSha2,
    JmtStockSha256,
    JmtStockPoseidon2Sponge,
    JmtStockPoseidon2Node,
    JmtBatchSha256,
    JmtBatchPoseidon2,
    ImmBatchKeccak256,
    ImmBatchSha3_384,
    ImmBatchSha3_512,
    ImmBatchBlake3,
    ImmBatchBaseline,
    ImmBatchBaseline48,
    ImmBatchBaseline64,
}

/// Arms in one group have the same tree, so one built state serves all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Group {
    ImmSha256,
    ImmPoseidon2,
    JmtSha256,
    JmtPoseidon2Sponge,
    JmtPoseidon2Node,
    ImmKeccak256,
    ImmSha3_384,
    ImmSha3_512,
    ImmBlake3,
    ImmBaseline,
    ImmBaseline48,
    ImmBaseline64,
}

/// What a witness looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// One proof per record.
    Chained,
    /// The unchanged `jmt` crate's proofs.
    Stock,
    /// One deduplicated witness per batch.
    Batch,
}

impl Arm {
    pub const ALL: [Self; 18] = [
        Self::ImmChainedSha2,
        Self::ImmChainedSha256,
        Self::ImmChainedPoseidon2,
        Self::ImmBatchSha256,
        Self::ImmBatchPoseidon2,
        Self::JmtStockSha2,
        Self::JmtStockSha256,
        Self::JmtStockPoseidon2Sponge,
        Self::JmtStockPoseidon2Node,
        Self::JmtBatchSha256,
        Self::JmtBatchPoseidon2,
        Self::ImmBatchKeccak256,
        Self::ImmBatchSha3_384,
        Self::ImmBatchSha3_512,
        Self::ImmBatchBlake3,
        Self::ImmBatchBaseline,
        Self::ImmBatchBaseline48,
        Self::ImmBatchBaseline64,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::ImmChainedSha2 => "imm_chained_sha2",
            Self::ImmChainedSha256 => "imm_chained_sha256",
            Self::ImmChainedPoseidon2 => "imm_chained_poseidon2",
            Self::ImmBatchSha256 => "imm_batch_sha256",
            Self::ImmBatchPoseidon2 => "imm_batch_poseidon2",
            Self::JmtStockSha2 => "jmt_stock_sha2",
            Self::JmtStockSha256 => "jmt_stock_sha256",
            Self::JmtStockPoseidon2Sponge => "jmt_stock_poseidon2_sponge",
            Self::JmtStockPoseidon2Node => "jmt_stock_poseidon2_node",
            Self::JmtBatchSha256 => "jmt_batch_sha256",
            Self::JmtBatchPoseidon2 => "jmt_batch_poseidon2",
            Self::ImmBatchKeccak256 => "imm_batch_keccak256",
            Self::ImmBatchSha3_384 => "imm_batch_sha3_384",
            Self::ImmBatchSha3_512 => "imm_batch_sha3_512",
            Self::ImmBatchBlake3 => "imm_batch_blake3",
            Self::ImmBatchBaseline => "imm_batch_baseline",
            Self::ImmBatchBaseline48 => "imm_batch_baseline48",
            Self::ImmBatchBaseline64 => "imm_batch_baseline64",
        }
    }

    pub fn elf(self) -> Elf {
        match self {
            Self::ImmChainedSha2 => include_elf!("imm_chained_sha2"),
            Self::ImmChainedSha256 => include_elf!("imm_chained_sha256"),
            Self::ImmChainedPoseidon2 => include_elf!("imm_chained_poseidon2"),
            Self::ImmBatchSha256 => include_elf!("imm_batch_sha256"),
            Self::ImmBatchPoseidon2 => include_elf!("imm_batch_poseidon2"),
            Self::JmtStockSha2 => include_elf!("jmt_stock_sha2"),
            Self::JmtStockSha256 => include_elf!("jmt_stock_sha256"),
            Self::JmtStockPoseidon2Sponge => include_elf!("jmt_stock_poseidon2_sponge"),
            Self::JmtStockPoseidon2Node => include_elf!("jmt_stock_poseidon2_node"),
            Self::JmtBatchSha256 => include_elf!("jmt_batch_sha256"),
            Self::JmtBatchPoseidon2 => include_elf!("jmt_batch_poseidon2"),
            Self::ImmBatchKeccak256 => include_elf!("imm_batch_keccak256"),
            Self::ImmBatchSha3_384 => include_elf!("imm_batch_sha3_384"),
            Self::ImmBatchSha3_512 => include_elf!("imm_batch_sha3_512"),
            Self::ImmBatchBlake3 => include_elf!("imm_batch_blake3"),
            Self::ImmBatchBaseline => include_elf!("imm_batch_baseline"),
            Self::ImmBatchBaseline48 => include_elf!("imm_batch_baseline48"),
            Self::ImmBatchBaseline64 => include_elf!("imm_batch_baseline64"),
        }
    }

    pub fn group(self) -> Group {
        match self {
            Self::ImmChainedSha2 | Self::ImmChainedSha256 | Self::ImmBatchSha256 => {
                Group::ImmSha256
            }
            Self::ImmChainedPoseidon2 | Self::ImmBatchPoseidon2 => Group::ImmPoseidon2,
            Self::JmtStockSha2 | Self::JmtStockSha256 | Self::JmtBatchSha256 => Group::JmtSha256,
            Self::JmtStockPoseidon2Sponge => Group::JmtPoseidon2Sponge,
            Self::JmtStockPoseidon2Node | Self::JmtBatchPoseidon2 => Group::JmtPoseidon2Node,
            Self::ImmBatchKeccak256 => Group::ImmKeccak256,
            Self::ImmBatchSha3_384 => Group::ImmSha3_384,
            Self::ImmBatchSha3_512 => Group::ImmSha3_512,
            Self::ImmBatchBlake3 => Group::ImmBlake3,
            Self::ImmBatchBaseline => Group::ImmBaseline,
            Self::ImmBatchBaseline48 => Group::ImmBaseline48,
            Self::ImmBatchBaseline64 => Group::ImmBaseline64,
        }
    }

    pub fn engine(self) -> Engine {
        match self {
            Self::ImmChainedSha2 | Self::ImmChainedSha256 | Self::ImmChainedPoseidon2 => {
                Engine::Chained
            }
            Self::ImmBatchSha256
            | Self::ImmBatchPoseidon2
            | Self::JmtBatchSha256
            | Self::JmtBatchPoseidon2
            | Self::ImmBatchKeccak256
            | Self::ImmBatchSha3_384
            | Self::ImmBatchSha3_512
            | Self::ImmBatchBlake3
            | Self::ImmBatchBaseline
            | Self::ImmBatchBaseline48
            | Self::ImmBatchBaseline64 => Engine::Batch,
            Self::JmtStockSha2
            | Self::JmtStockSha256
            | Self::JmtStockPoseidon2Sponge
            | Self::JmtStockPoseidon2Node => Engine::Stock,
        }
    }

    pub fn is_jmt(self) -> bool {
        matches!(
            self.group(),
            Group::JmtSha256 | Group::JmtPoseidon2Sponge | Group::JmtPoseidon2Node
        )
    }

    /// The size of the arm's digests, and so of its roots, in bytes.
    pub fn digest_bytes(self) -> usize {
        match self {
            Self::ImmBatchSha3_384 | Self::ImmBatchBaseline48 => 48,
            Self::ImmBatchSha3_512 | Self::ImmBatchBaseline64 => 64,
            _ => 32,
        }
    }

    /// The arms that hash nothing. They measure everything else a batch does, and prove nothing.
    pub fn is_baseline(self) -> bool {
        matches!(
            self,
            Self::ImmBatchBaseline | Self::ImmBatchBaseline48 | Self::ImmBatchBaseline64
        )
    }

    /// The no-hash arm with the same engine and digest width, which the arm's cost is measured
    /// against. Only the indexed map's batch engine has one.
    pub fn baseline(self) -> Option<Self> {
        if self.is_jmt() || self.engine() != Engine::Batch {
            return None;
        }
        Some(match self.digest_bytes() {
            48 => Self::ImmBatchBaseline48,
            64 => Self::ImmBatchBaseline64,
            _ => Self::ImmBatchBaseline,
        })
    }

    /// Runs the guest's engine on the host, counting the precompile calls the guest must make.
    pub fn native(self, witness: &[u8]) -> Output {
        type Sha = Sha256Raw<Native>;
        type Crate = Sha2Crate<Native>;
        type Pos = Poseidon2<Native>;
        match self {
            Self::ImmChainedSha2 => imm::chained::run::<Crate>(witness).into(),
            Self::ImmChainedSha256 => imm::chained::run::<Sha>(witness).into(),
            Self::ImmChainedPoseidon2 => imm::chained::run::<Pos>(witness).into(),
            Self::ImmBatchSha256 => imm::batch::run::<Sha>(witness).into(),
            Self::ImmBatchPoseidon2 => imm::batch::run::<Pos>(witness).into(),
            Self::JmtStockSha2 => stock::run::<Crate, Sha2Counted<Native>>(witness).into(),
            Self::JmtStockSha256 => stock::run::<Sha, Sha256Stream<Native>>(witness).into(),
            Self::JmtStockPoseidon2Sponge => {
                stock::run::<Pos, PoseidonSponge<Native>>(witness).into()
            }
            Self::JmtStockPoseidon2Node => stock::run::<Pos, PoseidonNode<Native>>(witness).into(),
            Self::JmtBatchSha256 => jellyfish::batch::run::<Sha>(witness).into(),
            Self::JmtBatchPoseidon2 => jellyfish::batch::run::<Pos>(witness).into(),
            Self::ImmBatchKeccak256 => imm::batch::run::<Keccak256<Native>>(witness).into(),
            Self::ImmBatchSha3_384 => imm::batch::run::<Sha3_384<Native>>(witness).into(),
            Self::ImmBatchSha3_512 => imm::batch::run::<Sha3_512<Native>>(witness).into(),
            Self::ImmBatchBlake3 => imm::batch::run::<Blake3<Native>>(witness).into(),
            Self::ImmBatchBaseline => imm::batch::run::<NoHash<8>>(witness).into(),
            Self::ImmBatchBaseline48 => imm::batch::run::<NoHash<12>>(witness).into(),
            Self::ImmBatchBaseline64 => imm::batch::run::<NoHash<16>>(witness).into(),
        }
    }
}

/// What a guest commits, at any digest width: the public values' fields, and their bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub abi_version: u32,
    pub state_version: u32,
    pub height: u32,
    pub stop_after: u32,
    pub flags: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub reserved: u32,
    pub old_len: u64,
    pub new_len: u64,
    pub batch_len: u64,
    pub old_root: Vec<u8>,
    pub new_root: Vec<u8>,
    pub batch_hash: Vec<u8>,
    bytes: Vec<u8>,
}

impl Output {
    /// The bytes the guest commits.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl<D: PodDigest> From<PublicValues<D>> for Output {
    fn from(values: PublicValues<D>) -> Self {
        Self {
            abi_version: values.abi_version,
            state_version: values.state_version,
            height: values.height,
            stop_after: values.stop_after,
            flags: values.flags,
            key_size: values.key_size,
            value_size: values.value_size,
            reserved: values.reserved,
            old_len: values.old_len,
            new_len: values.new_len,
            batch_len: values.batch_len,
            old_root: values.old_root.as_ref().to_vec(),
            new_root: values.new_root.as_ref().to_vec(),
            batch_hash: values.batch_hash.as_ref().to_vec(),
            bytes: values.as_bytes().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command line, the results file and the guest names agree on every arm's name.
    #[test]
    fn names_agree() {
        for arm in Arm::ALL {
            let clap = arm.to_possible_value().expect("every arm is listed");
            assert_eq!(clap.get_name(), arm.name(), "{arm:?}");
            let serde = serde_json::to_string(&arm).expect("an arm serializes");
            assert_eq!(serde, format!("\"{}\"", arm.name()), "{arm:?}");
            assert_eq!(
                serde_json::from_str::<Arm>(&serde).expect("and parses back"),
                arm
            );
        }
        let mut names: Vec<_> = Arm::ALL.iter().map(|arm| arm.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Arm::ALL.len());
    }

    #[test]
    fn baselines_match_widths() {
        for arm in Arm::ALL {
            match arm.baseline() {
                Some(baseline) => {
                    assert!(baseline.is_baseline());
                    assert_eq!(baseline.digest_bytes(), arm.digest_bytes(), "{arm:?}");
                    assert_eq!(baseline.engine(), Engine::Batch);
                }
                None => assert!(arm.is_jmt() || arm.engine() != Engine::Batch, "{arm:?}"),
            }
        }
    }
}
