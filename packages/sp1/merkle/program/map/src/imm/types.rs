//! Leaves, proofs and witnesses. See the module notice in `imm` for the origin of this code.

use borsh::{BorshDeserialize, BorshSerialize};

use crate::hash::{Digest, ImmHasher, PodDigest};

/// A leaf of the sorted linked list the tree commits to. Its position is the path to it, so it does
/// not hold its index. Batch witnesses hold leaves in place, so the field order is fixed.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Leaf<D = Digest> {
    pub key: D,
    pub value: D,
    pub next_key: D,
}

impl<D: PodDigest> Leaf<D> {
    /// The sentinel at index 0, whose zero key is below every other key.
    pub const fn empty() -> Self {
        Self {
            key: D::ZERO,
            value: D::ZERO,
            next_key: D::ZERO,
        }
    }

    pub fn hash<H: ImmHasher<Digest = D>>(&self) -> D {
        H::leaf(&self.key, &self.value, &self.next_key)
    }
}

/// The siblings from a leaf up to the internal root, lowest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MerkleProof<D = Digest> {
    pub siblings: Vec<D>,
}

/// A leaf and where it sits.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MembershipProof<D = Digest> {
    pub leaf: Leaf<D>,
    pub index: u64,
    pub merkle_proof: MerkleProof<D>,
}

/// The leaf whose key is the largest below an absent key.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct NonMembershipProof<D = Digest> {
    pub low_leaf: Leaf<D>,
    pub index: u64,
    pub merkle_proof: MerkleProof<D>,
}

/// What an update needs beyond the key and values a guest derives.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct UpdateWitness<D = Digest> {
    pub membership_proof: MembershipProof<D>,
}

/// What an insert needs. The slot's siblings are read after the low leaf changes, since the two
/// paths can share upper levels.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct InsertWitness<D = Digest> {
    pub non_membership_proof: NonMembershipProof<D>,
    pub slot_proof: MerkleProof<D>,
}

/// One record's proof in a chained batch.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum RecordWitness<D = Digest> {
    Insert(InsertWitness<D>),
    Update(UpdateWitness<D>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexedMerkleMapError {
    KeyAlreadyExists,
    KeyDoesNotExist,
    TreeFull,
    InvalidProof,
    InvalidWitness,
    InvalidLeafIndex,
    RootMismatch,
}

impl core::fmt::Display for IndexedMerkleMapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl core::error::Error for IndexedMerkleMapError {}
