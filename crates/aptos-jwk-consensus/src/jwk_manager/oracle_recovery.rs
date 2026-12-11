//! Persisted Oracle progress shared by recovery, live commits, and JWK signing.

use anyhow::Result;
use api_types::on_chain_config::oracle_state::OracleSourceState;
use aptos_logger::{error, info, warn};
use futures_util::future::BoxFuture;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    time::timeout,
};

type Reader =
    dyn Fn(Option<u64>) -> BoxFuture<'static, Result<(u64, Vec<OracleSourceState>)>> + Send + Sync;
static READER: OnceLock<Arc<Reader>> = OnceLock::new();
static PROGRESS: LazyLock<watch::Sender<RecoveryState>> =
    LazyLock::new(|| watch::channel(RecoveryState::default()).0);

#[derive(Default)]
pub(super) struct RecoveryState {
    pub(super) generation: u64,
    pub(super) snapshot: Option<Arc<RecoverySnapshot>>,
    pub(super) notice: u64,
    pub(super) pending_commit: Option<u64>,
    snapshot_checkpoint: u64,
    nonces: BTreeMap<(u32, u64), (u64, u128)>,
}

impl RecoveryState {
    pub(super) fn committed_nonce(&self, source: (u32, u64)) -> Option<u128> {
        self.nonces.get(&source).map(|(_, nonce)| *nonce)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistedOracleDelta {
    pub block: u64,
    pub source: (u32, u64),
    pub nonce: u128,
}

/// Close the signing window before a block containing Oracle changes can persist.
pub fn mark_live_commit_pending(block: u64) {
    PROGRESS.send_modify(|state| {
        state.pending_commit = Some(
            state
                .pending_commit
                .map_or(block, |previous| previous.max(block)),
        );
    });
}

/// Called by the SDK commit loop after an explicit persistence acknowledgement.
pub fn publish_live_commit(checkpoint: u64, deltas: &[PersistedOracleDelta]) -> Result<()> {
    anyhow::ensure!(
        deltas.iter().all(|delta| delta.block <= checkpoint),
        "Oracle delta is ahead of persistence"
    );
    PROGRESS.send_modify(|state| {
        for delta in deltas {
            if delta.block <= state.snapshot_checkpoint {
                continue;
            }
            let entry = state
                .nonces
                .entry(delta.source)
                .or_insert((delta.block, delta.nonce));
            if delta.nonce >= entry.1 {
                *entry = (entry.0.max(delta.block), delta.nonce);
            }
        }
        if state
            .pending_commit
            .is_some_and(|height| height <= checkpoint)
        {
            state.pending_commit = None;
        }
    });
    info!(
        checkpoint = checkpoint,
        entries = deltas.len(),
        "persisted Oracle deltas merged"
    );
    Ok(())
}

pub(super) struct RecoverySnapshot {
    pub(super) checkpoint: u64,
    pub(super) sources: Vec<OracleSourceState>,
    ack: Mutex<Option<oneshot::Sender<()>>>,
}

impl RecoverySnapshot {
    pub(super) fn acknowledge(&self) {
        if let Some(tx) = self
            .ack
            .lock()
            .expect("Oracle recovery ack lock poisoned")
            .take()
        {
            let _ = tx.send(());
        }
    }
}

pub fn install_reader(reader: Arc<Reader>) {
    assert!(
        READER.set(reader).is_ok(),
        "Oracle recovery reader already installed"
    );
    PROGRESS.send_modify(|state| state.generation = 1);
}

pub fn begin(replaying: bool) -> Option<u64> {
    READER.get()?;
    let mut generation = None;
    PROGRESS.send_if_modified(|state| {
        if replaying || (state.generation == 1 && state.snapshot.is_none()) {
            state.generation += 1;
            state.snapshot = None;
            generation = Some(state.generation);
            true
        } else {
            false
        }
    });
    if let Some(generation) = generation {
        info!("oracle recovery gate closed: generation={generation}, replaying={replaying}");
    }
    generation
}

pub async fn finish(generation: u64, target: Option<u64>) -> Result<()> {
    let reader = READER.get().expect("Oracle recovery reader not installed");
    let (checkpoint, sources) = reader(target).await?;
    info!(
        generation = generation,
        checkpoint = checkpoint,
        source_count = sources.len(),
        "oracle recovery snapshot read once"
    );
    let (ack, mut applied) = oneshot::channel();
    let snapshot = Arc::new(RecoverySnapshot {
        checkpoint,
        sources,
        ack: Mutex::new(Some(ack)),
    });

    let installed = PROGRESS.send_if_modified(|state| {
        if state.generation != generation {
            return false;
        }
        state.nonces.retain(|_, (block, _)| *block > checkpoint);
        for source in &snapshot.sources {
            state
                .nonces
                .entry((source.source_type, source.source_id))
                .or_insert((checkpoint, source.latest_nonce));
        }
        state.snapshot_checkpoint = checkpoint;
        state.snapshot = Some(Arc::clone(&snapshot));
        state.notice += 1;
        true
    });
    if !installed {
        return Ok(());
    }
    let publish = move || {
        PROGRESS.send_if_modified(|state| {
            if state.generation != generation {
                return false;
            }
            state.notice += 1;
            true
        })
    };
    tokio::spawn(async move {
        loop {
            match timeout(Duration::from_secs(2), &mut applied).await {
                Ok(Ok(())) => {
                    info!(
                        generation = generation,
                        checkpoint = checkpoint,
                        "oracle recovery application acknowledged"
                    );
                    return;
                },
                Ok(Err(error)) => {
                    error!("oracle recovery acknowledgement closed: generation={generation}, error={error}");
                    return;
                },
                Err(_) => {
                    if !publish() {
                        return;
                    }
                    warn!(
                        generation = generation,
                        checkpoint = checkpoint,
                        "oracle recovery snapshot resent without reread"
                    );
                },
            }
        }
    });
    Ok(())
}

pub(super) fn subscribe() -> watch::Receiver<RecoveryState> {
    PROGRESS.subscribe()
}

pub(super) fn current() -> watch::Ref<'static, RecoveryState> {
    PROGRESS.borrow()
}
