//! Exclusive host storage and the independent portable fMP4 archive.
use super::*;
use crate::state_codec::{Reader, StateCodec};

/// Hash of two stable, opaque host identifiers. Never use a temporary URL or lease token.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StoreIdentity(pub(super) [u8; 32]);
impl StoreIdentity {
    pub fn new(backend: &[u8], object: &[u8]) -> EngineResult<Self> {
        use sha2::{Digest, Sha256};
        if backend.is_empty() || object.is_empty() {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        let mut hash = Sha256::new();
        hash.update(b"hls-engine-store-v1");
        hash.update((backend.len() as u64).to_be_bytes());
        hash.update(backend);
        hash.update(object);
        Ok(Self(hash.finalize().into()))
    }
}

/// Actual status under the lease. None for a missing object, Some(0) for an empty one.
/// Return the latest complete archive, even if the previous acknowledgement was lost.
#[derive(PartialEq, Eq)]
pub struct StoreStatus {
    pub identity: StoreIdentity,
    pub length: Option<u64>,
    pub archive: Option<Vec<u8>>,
    pub sealed: bool,
    pub exclusive: bool,
    pub readable: bool,
    pub truncatable: bool,
    pub atomic_checkpoints: bool,
    pub exact_u64: bool,
    pub durability: CheckpointDurability,
}

/// Host errors contain no paths, credentials or exception strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreError {
    Unsupported,
    Conflict,
    Quota,
    Io,
    /// Possibly applied. Stop and inspect the latest archive under a new valid lease.
    Uncertain,
    Corruption,
    Cancelled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StoreStage {
    Inspect,
    Intent,
    Create,
    Read,
    Truncate,
    Append,
    Persist,
    Checkpoint,
    Finalizing,
    Seal,
    Completed,
}
impl StoreError {
    pub(super) fn at(self, stage: StoreStage) -> EngineError {
        use EngineErrorKind as K;
        let mut e = fail(match self {
            Self::Unsupported => K::InvalidOptions,
            Self::Conflict => K::ResumeConflict,
            Self::Corruption => K::ResumeCorruption,
            Self::Cancelled => K::Cancelled,
            _ => K::Output,
        });
        e.store = Some((stage, self));
        e
    }
}
#[cfg(not(target_arch = "wasm32"))]
pub type StoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = std::result::Result<T, StoreError>> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type StoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = std::result::Result<T, StoreError>> + 'a>>;

#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub trait StoreBound: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send> StoreBound for T {}
#[doc(hidden)]
#[cfg(target_arch = "wasm32")]
pub trait StoreBound {}
#[cfg(target_arch = "wasm32")]
impl<T> StoreBound for T {}

/// An already acquired exclusive lease covering **both** media and archive.
/// Fence every operation, including mutations completing after cancellation/drop.
/// Drain outstanding operations or revoke their authority before handing off.
/// Never retry a mutation with unknown outcome. All acknowledgements are awaited.
#[doc = include_str!("../../../docs/portable-recovery.md")]
pub trait RecoveryStore: StoreBound {
    /// Read only. Reject oversized archives before allocating them.
    fn inspect(&mut self, archive_limit: usize) -> StoreFuture<'_, StoreStatus>;
    /// Exclusive create after a zero-prefix intent. Fail on any existing object.
    fn create(&mut self) -> StoreFuture<'_, ()>;
    /// Return actual count, zero only at EOF. Short reads are supported.
    fn read_at<'a>(&'a mut self, offset: u64, buffer: &'a mut [u8]) -> StoreFuture<'a, usize>;
    /// Shorten this object only. Never extend or replace it.
    fn truncate(&mut self, length: u64) -> StoreFuture<'_, ()>;
    /// Check the current length atomically and report exact positive progress.
    fn append<'a>(&'a mut self, expected_offset: u64, bytes: &'a [u8]) -> StoreFuture<'a, usize>;
    /// Acknowledge all prior media changes through this offset at the requested level.
    fn persist(&mut self, length: u64, durability: CheckpointDurability) -> StoreFuture<'_, ()>;
    /// Durable atomic compare-and-replace. Revision zero means absent.
    fn commit_checkpoint<'a>(
        &'a mut self,
        expected_revision: u64,
        checkpoint: &'a PortableCheckpoint,
    ) -> StoreFuture<'a, ()>;
    /// Idempotently verify identity, length and SHA-256, then seal against further writes.
    fn seal<'a>(&'a mut self, intent: &'a PortableCheckpoint) -> StoreFuture<'a, ()>;
}

pub const PORTABLE_CHECKPOINT_SCHEMA_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"HLSPRT01";
const OVERHEAD: usize = 8 + 8 + 32 * 3 + 8 + 4 + 3 + 8 + 32;

/// Opaque single-output archive. Only engine state encoding is shared with native files.
/// Use the binary representation on JS bridges to retain every u64 exactly.
#[derive(Clone)]
pub struct PortableCheckpoint {
    pub(super) revision: u64,
    pub(super) inner: EngineCheckpoint,
}
impl std::fmt::Debug for PortableCheckpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortableCheckpoint")
            .field("revision", &self.revision)
            .field("bytes", &self.inner.bytes)
            .field("completed", &self.inner.completed)
            .finish_non_exhaustive()
    }
}
impl PortableCheckpoint {
    pub fn schema_version(&self) -> u32 {
        PORTABLE_CHECKPOINT_SCHEMA_VERSION
    }
    pub fn configuration_id(&self) -> &[u8; 32] {
        self.inner.configuration_id()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn identity(&self) -> StoreIdentity {
        StoreIdentity(self.inner.destination)
    }
    pub fn bytes_written(&self) -> u64 {
        self.inner.bytes
    }
    pub fn prefix_sha256(&self) -> &[u8; 32] {
        &self.inner.prefix
    }
    pub fn next_sequence(&self) -> u32 {
        self.inner.sequence
    }
    pub fn durability(&self) -> CheckpointDurability {
        self.inner.durability()
    }
    /// Includes completed archives. Both states can be recovered offline.
    pub fn is_finalizing(&self) -> bool {
        self.inner.finalizing
    }
    pub fn is_completed(&self) -> bool {
        self.inner.completed
    }
    pub(super) fn check_budget(&self, limit: usize) -> EngineResult<()> {
        if self.inner.state.len().saturating_add(OVERHEAD)
            > limit.min(recovery::MAX_CHECKPOINT_BYTES)
        {
            return Err(fail(EngineErrorKind::BudgetExceeded));
        }
        Ok(())
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        let cp = &self.inner;
        let mut out = Vec::with_capacity(OVERHEAD + cp.state.len());
        out.extend_from_slice(MAGIC);
        self.revision.put(&mut out);
        cp.destination.put(&mut out);
        cp.configuration.put(&mut out);
        cp.prefix.put(&mut out);
        cp.bytes.put(&mut out);
        cp.sequence.put(&mut out);
        cp.synced.put(&mut out);
        cp.finalizing.put(&mut out);
        cp.completed.put(&mut out);
        cp.state.len().put(&mut out);
        out.extend_from_slice(&cp.state);
        out.extend_from_slice(&crate::resume::digest(&out));
        out
    }
    pub fn from_bytes(bytes: &[u8]) -> EngineResult<Self> {
        let bad = || fail(EngineErrorKind::ResumeCorruption);
        if bytes.len() > recovery::MAX_CHECKPOINT_BYTES {
            return Err(fail(EngineErrorKind::BudgetExceeded));
        }
        if bytes.len() <= OVERHEAD {
            return Err(bad());
        }
        let (body, sum) = bytes.split_at(bytes.len() - 32);
        if crate::resume::digest(body) != sum {
            return Err(bad());
        }
        if !body.starts_with(MAGIC) {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        let mut r = Reader(&body[MAGIC.len()..]);
        let revision = u64::get(&mut r).map_err(|_| bad())?;
        let inner = EngineCheckpoint {
            destination: StateCodec::get(&mut r).map_err(|_| bad())?,
            configuration: StateCodec::get(&mut r).map_err(|_| bad())?,
            prefix: StateCodec::get(&mut r).map_err(|_| bad())?,
            bytes: StateCodec::get(&mut r).map_err(|_| bad())?,
            sequence: StateCodec::get(&mut r).map_err(|_| bad())?,
            synced: StateCodec::get(&mut r).map_err(|_| bad())?,
            finalizing: StateCodec::get(&mut r).map_err(|_| bad())?,
            completed: StateCodec::get(&mut r).map_err(|_| bad())?,
            state: {
                let len = usize::get(&mut r).map_err(|_| bad())?;
                if len != r.0.len() {
                    return Err(bad());
                }
                r.0.to_vec()
            },
            aac_repair: false,
            output: 0,
            classic: false,
            publication: None,
            sealed: false,
            outputs: vec![],
            sidecars: None,
        };
        if revision == 0
            || (!inner.completed && revision == u64::MAX)
            || inner.sequence == 0
            || (inner.completed && !inner.finalizing)
            || (inner.bytes == 0) != (revision == 1)
            || (inner.bytes == 0
                && (inner.sequence != 1
                    || inner.finalizing
                    || inner.prefix != crate::resume::digest(&[])))
        {
            return Err(bad());
        }
        Ok(Self { revision, inner })
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for PortableCheckpoint {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.to_bytes())
    }
}
#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for PortableCheckpoint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Archive;
        impl<'de> serde::de::Visitor<'de> for Archive {
            type Value = PortableCheckpoint;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a portable checkpoint byte array")
            }
            fn visit_bytes<E: serde::de::Error>(
                self,
                bytes: &[u8],
            ) -> std::result::Result<Self::Value, E> {
                PortableCheckpoint::from_bytes(bytes).map_err(E::custom)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                use serde::de::Error as _;
                let mut bytes = Vec::new();
                while let Some(b) = seq.next_element::<u8>()? {
                    if bytes.len() >= recovery::MAX_CHECKPOINT_BYTES {
                        return Err(A::Error::custom("portable checkpoint too large"));
                    }
                    bytes.push(b);
                }
                self.visit_bytes(&bytes)
            }
        }
        d.deserialize_bytes(Archive)
    }
}
