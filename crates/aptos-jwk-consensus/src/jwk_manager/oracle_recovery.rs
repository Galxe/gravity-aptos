//! A watch value is the complete durable view. Slow or newly started managers
//! can skip notifications and still observe all sources, including idle ones.

use anyhow::{ensure, Result};
use once_cell::sync::Lazy;
use std::collections::BTreeMap;
use tokio::sync::watch;

type Source = (u32, u64);

static PROGRESS: Lazy<watch::Sender<RecoveryState>> =
    Lazy::new(|| watch::channel(RecoveryState::default()).0);

#[derive(Default)]
pub(super) struct RecoveryState {
    pub(super) generation: u64,
    pub(super) ready: bool,
    checkpoint: u64,
    nonces: BTreeMap<Source, (u64, u128)>,
    pending: BTreeMap<Source, u64>,
}

impl RecoveryState {
    pub(super) fn committed_nonce(&self, source: Source) -> Option<u128> {
        self.nonces.get(&source).map(|(_, nonce)| *nonce)
    }

    pub(super) fn signing_nonce(&self, source: Source, applied: u64) -> Result<Option<u128>> {
        ensure!(
            self.generation == applied
                && (self.generation == 0 || self.ready)
                && !self.pending.contains_key(&source),
            "Oracle source {source:?} is waiting for persisted progress"
        );
        // A new source starts at zero. Before the SDK publisher is enabled,
        // absence must leave the existing JWK subscription authoritative.
        Ok(self
            .committed_nonce(source)
            .or((self.generation != 0).then_some(0)))
    }

    pub(super) fn check_proposal(
        &self,
        source: Option<Source>,
        applied: u64,
        version: u64,
    ) -> Result<()> {
        if let Some(source) = source {
            if let Some(nonce) = self.signing_nonce(source, applied)? {
                ensure!(
                    nonce.checked_add(1) == Some(u128::from(version)),
                    "Oracle proposal does not follow persisted progress"
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistedOracleDelta {
    pub block: u64,
    pub source: (u32, u64),
    pub nonce: u128,
}

/// Only affected sources need to wait for persistence.
pub fn mark_live_commit_pending(deltas: &[PersistedOracleDelta]) {
    PROGRESS.send_modify(|state| {
        for delta in deltas {
            let height = state.pending.entry(delta.source).or_default();
            *height = (*height).max(delta.block);
        }
    });
}

pub fn publish_live_commit(checkpoint: u64, deltas: &[PersistedOracleDelta]) -> Result<()> {
    ensure!(
        deltas.iter().all(|delta| delta.block <= checkpoint),
        "Oracle delta is ahead of persistence"
    );
    PROGRESS.send_modify(|state| {
        for delta in deltas {
            if delta.block > state.checkpoint {
                let entry = state.nonces.entry(delta.source).or_default();
                if delta.block >= entry.0 && delta.nonce >= entry.1 {
                    *entry = (delta.block, delta.nonce);
                }
            }
            if state
                .pending
                .get(&delta.source)
                .is_some_and(|block| *block <= delta.block)
            {
                state.pending.remove(&delta.source);
            }
        }
    });
    Ok(())
}

/// Generation zero is reserved for nodes without a durable progress publisher.
pub fn enable() {
    PROGRESS.send_modify(|state| state.generation = 1);
}

pub fn begin(replaying: bool) -> Option<u64> {
    let mut generation = None;
    PROGRESS.send_if_modified(|state| {
        if state.generation == 0 || (!replaying && state.ready) {
            return false;
        }
        state.generation += 1;
        state.ready = false;
        generation = Some(state.generation);
        true
    });
    generation
}

/// A commit may have arrived while the SDK was reading this checkpoint.
pub fn publish_snapshot(
    generation: u64,
    checkpoint: u64,
    sources: impl IntoIterator<Item = (Source, u128)>,
) -> Result<()> {
    let mut result = Ok(());
    PROGRESS.send_if_modified(|state| {
        if state.generation != generation || state.ready {
            return false;
        }
        if checkpoint < state.checkpoint {
            result = Err(anyhow::anyhow!("Oracle recovery checkpoint regressed"));
            return false;
        }
        state.nonces.retain(|_, (block, _)| *block > checkpoint);
        for (source, nonce) in sources {
            state.nonces.entry(source).or_insert((checkpoint, nonce));
        }
        state.pending.retain(|_, block| *block > checkpoint);
        state.checkpoint = checkpoint;
        state.ready = true;
        true
    });
    result
}

pub(super) fn subscribe() -> watch::Receiver<RecoveryState> {
    PROGRESS.subscribe()
}

pub(super) fn current() -> watch::Ref<'static, RecoveryState> {
    PROGRESS.borrow()
}
