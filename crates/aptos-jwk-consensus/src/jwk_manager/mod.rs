// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

pub mod oracle_recovery;

use crate::{
    jwk_observer::JWKObserver,
    network::IncomingRpcRequest,
    types::{JWKConsensusMsg, ObservedUpdate, ObservedUpdateResponse},
    update_certifier::TUpdateCertifier,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use aptos_channels::{aptos_channel, message_queues::QueueStyle};
use aptos_crypto::{bls12381::PrivateKey, SigningKey};
use aptos_logger::{debug, error, info, warn};
use aptos_types::{
    account_address::AccountAddress,
    epoch_state::EpochState,
    jwks::{
        jwk::JWKMoveStruct, AllProvidersJWKs, Issuer, OIDCProvider, ObservedJWKs,
        ObservedJWKsUpdated, ProviderJWKs, QuorumCertifiedUpdate, SupportedOIDCProviders,
    },
    move_any::Any as MoveAny,
    validator_txn::{Topic, ValidatorTransaction},
};
use aptos_validator_transaction_pool::{TxnGuard, VTxnPoolState};
use futures_channel::oneshot;
use futures_util::{
    future::{join_all, AbortHandle},
    FutureExt, StreamExt,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

/// `JWKManager` executes per-issuer JWK consensus sessions
/// and updates validator txn pool with quorum-certified JWK updates.
pub struct JWKManager {
    applied_recovery_generation: u64,
    /// Some useful metadata.
    my_addr: AccountAddress,
    epoch_state: Arc<EpochState>,

    /// Used to sign JWK observations before sharing them with peers.
    consensus_key: Arc<PrivateKey>,

    /// The sub-process that collects JWK updates from peers and aggregate them into a quorum-certified JWK update.
    update_certifier: Arc<dyn TUpdateCertifier>,

    /// When a quorum-certified JWK update is available, use this to put it into the validator transaction pool.
    vtxn_pool: VTxnPoolState,

    /// The JWK consensus states of all the issuers.
    states_by_issuer: HashMap<Issuer, PerProviderState>,

    /// Whether a CLOSE command has been received.
    stopped: bool,

    qc_update_tx: aptos_channel::Sender<Issuer, QuorumCertifiedUpdate>,
    qc_update_rx: aptos_channel::Receiver<Issuer, QuorumCertifiedUpdate>,
    jwk_observers: Vec<JWKObserver>,
}

impl JWKManager {
    pub fn new(
        consensus_key: Arc<PrivateKey>,
        my_addr: AccountAddress,
        epoch_state: Arc<EpochState>,
        update_certifier: Arc<dyn TUpdateCertifier>,
        vtxn_pool: VTxnPoolState,
    ) -> Self {
        let (qc_update_tx, qc_update_rx) = aptos_channel::new(QueueStyle::KLAST, 1, None);
        Self {
            applied_recovery_generation: 0,
            consensus_key,
            my_addr,
            epoch_state,
            update_certifier,
            vtxn_pool,
            states_by_issuer: HashMap::default(),
            stopped: false,
            qc_update_tx,
            qc_update_rx,
            jwk_observers: vec![],
        }
    }

    pub async fn run(
        mut self,
        oidc_providers: Option<SupportedOIDCProviders>,
        observed_jwks: Option<ObservedJWKs>,
        mut jwk_updated_rx: aptos_channel::Receiver<(), ObservedJWKsUpdated>,
        mut rpc_req_rx: aptos_channel::Receiver<
            AccountAddress,
            (AccountAddress, IncomingRpcRequest),
        >,
        close_rx: oneshot::Receiver<oneshot::Sender<()>>,
    ) {
        self.reset_with_on_chain_state(observed_jwks.unwrap_or_default().into_providers_jwks())
            .unwrap();

        let (local_observation_tx, mut local_observation_rx) =
            aptos_channel::new(QueueStyle::KLAST, 100, None);

        let providers = oidc_providers.unwrap_or_default().into_provider_vec();
        let oracle_issuers = providers
            .iter()
            .filter_map(|provider| {
                Self::extract_source_key(&provider.name)
                    .map(|source| (provider.name.clone(), source))
            })
            .collect::<Vec<_>>();
        let mut recovery = oracle_recovery::subscribe();
        recovery.mark_changed();
        let mut last_recovery_notice = 0;

        self.jwk_observers = providers
            .into_iter()
            .filter_map(|provider| {
                let OIDCProvider {
                    name,
                    config_url,
                    onchain_nonce,
                } = provider;
                let maybe_issuer = String::from_utf8(name);
                let maybe_config_url = String::from_utf8(config_url);
                match (maybe_issuer, maybe_config_url) {
                    (Ok(issuer), Ok(config_url)) => Some(JWKObserver::spawn(
                        self.epoch_state.epoch,
                        self.my_addr,
                        issuer,
                        config_url,
                        Duration::from_secs(10),
                        local_observation_tx.clone(),
                    )),
                    (maybe_issuer, maybe_config_url) => {
                        warn!(
                            "unable to spawn observer, issuer={:?}, config_url={:?}",
                            maybe_issuer, maybe_config_url
                        );
                        None
                    },
                }
            })
            .collect();

        let mut close_rx = close_rx.into_stream();

        while !self.stopped {
            let handle_result = tokio::select! {
                changed = recovery.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let (generation, snapshot) = {
                        let state = recovery.borrow_and_update();
                        if state.notice == last_recovery_notice {
                            continue;
                        }
                        last_recovery_notice = state.notice;
                        (state.generation, state.snapshot.clone())
                    };
                    if let Some(snapshot) = snapshot {
                        self.apply_recovery_snapshot(generation, &snapshot, &oracle_issuers)
                    } else {
                        Ok(())
                    }
                },
                jwk_updated = jwk_updated_rx.select_next_some() => {
                    let ObservedJWKsUpdated { mut jwks, .. } = jwk_updated;
                    if oracle_recovery::current().generation != 0 {
                        jwks.entries.retain(|provider| Self::extract_source_key(&provider.issuer).is_none());
                    }
                    self.reset_with_on_chain_state(jwks)
                },
                (_sender, msg) = rpc_req_rx.select_next_some() => {
                    self.process_peer_request(msg)
                },
                qc_update = self.qc_update_rx.select_next_some() => {
                    self.process_quorum_certified_update(qc_update)
                },
                (issuer, jwks, observed_nonce) = local_observation_rx.select_next_some() => {
                    let jwks = jwks.into_iter().map(JWKMoveStruct::from).collect();
                    self.process_new_observation(issuer, jwks, observed_nonce)
                },
                ack_tx = close_rx.select_next_some() => {
                    self.tear_down(ack_tx.ok()).await
                }
            };

            if let Err(e) = handle_result {
                error!(
                    epoch = self.epoch_state.epoch,
                    "JWKManager handling error: {}", e
                );
            }
        }
    }

    fn apply_recovery_snapshot(
        &mut self,
        generation: u64,
        snapshot: &oracle_recovery::RecoverySnapshot,
        issuers: &[(Issuer, (u32, u64))],
    ) -> Result<()> {
        let current = oracle_recovery::current();
        if current.generation != generation {
            return Ok(());
        }
        if self.applied_recovery_generation != generation {
            for (issuer, source) in issuers {
                if let Some(progress) = snapshot
                    .sources
                    .iter()
                    .find(|s| (s.source_type, s.source_id) == *source)
                {
                    let state = self.states_by_issuer.entry(issuer.clone()).or_default();
                    if state.convert_oracle_nonce()? < progress.latest_nonce {
                        state.refresh_committed_oracle_progress(issuer, progress.latest_nonce)?;
                    }
                }
            }
            self.applied_recovery_generation = generation;
            info!(
                generation = generation,
                checkpoint = snapshot.checkpoint,
                "oracle recovery snapshot applied; signing ready"
            );
        } else {
            info!(
                generation = generation,
                checkpoint = snapshot.checkpoint,
                "oracle recovery duplicate snapshot ignored"
            );
        }
        snapshot.acknowledge();
        Ok(())
    }

    async fn tear_down(&mut self, ack_tx: Option<oneshot::Sender<()>>) -> Result<()> {
        self.stopped = true;
        let futures = std::mem::take(&mut self.jwk_observers)
            .into_iter()
            .map(JWKObserver::shutdown)
            .collect::<Vec<_>>();
        join_all(futures).await;
        if let Some(tx) = ack_tx {
            let _ = tx.send(());
        }
        Ok(())
    }

    /// Triggered by an observation thread periodically.
    pub fn process_new_observation(
        &mut self,
        issuer: Issuer,
        jwks: Vec<JWKMoveStruct>,
        observed_nonce: Option<u128>,
    ) -> Result<()> {
        debug!(
            epoch = self.epoch_state.epoch,
            issuer = String::from_utf8(issuer.clone()).ok(),
            observed_nonce = ?observed_nonce,
            "Processing new observation."
        );
        let recovery = observed_nonce.map(|_| oracle_recovery::current());
        if let Some(recovery) = &recovery {
            ensure!(
                self.applied_recovery_generation == recovery.generation
                    && recovery.pending_commit.is_none(),
                "Oracle signing is waiting for persisted progress (generation {}, pending {:?})",
                recovery.generation,
                recovery.pending_commit
            );
        }
        let state = self.states_by_issuer.entry(issuer.clone()).or_default();
        if let Some(recovery) = &recovery {
            let source = Self::extract_source_key(&issuer)
                .ok_or_else(|| anyhow!("Oracle observation has an invalid source identity"))?;
            if let Some(nonce) = recovery.committed_nonce(source) {
                state.refresh_committed_oracle_progress(&issuer, nonce)?;
            } else if recovery.generation != 0 {
                ensure!(
                    state.convert_oracle_nonce()? == 0,
                    "No persisted progress for known Oracle source {source:?}"
                );
            }
        }
        state.observed = Some(jwks.clone());

        // Determine if update is needed based on source type
        let needs_update = match observed_nonce {
            Some(nonce) => {
                // For blockchain events: compare nonce (version) only
                let on_chain_version = state.convert_oracle_nonce()?;
                let should_update = nonce > on_chain_version;
                if should_update {
                    debug!(
                        epoch = self.epoch_state.epoch,
                        issuer = String::from_utf8(issuer.clone()).ok(),
                        observed_nonce = nonce,
                        on_chain_version = on_chain_version,
                        "Blockchain source needs update (version comparison)"
                    );
                }
                should_update
            },
            None => {
                // For JWK sources (https://): compare full jwks content
                state.observed.as_ref() != state.on_chain.as_ref().map(ProviderJWKs::jwks)
            },
        };

        if needs_update {
            let observed = ProviderJWKs {
                issuer: issuer.clone(),
                version: state
                    .on_chain_version()
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("JWK proposal version overflow"))?,
                jwks,
            };
            let signature = self
                .consensus_key
                .sign(&observed)
                .map_err(|e| anyhow!("crypto material error occurred duing signing: {e}"))?;
            let abort_handle = self.update_certifier.start_produce(
                self.epoch_state.clone(),
                observed.clone(),
                self.qc_update_tx.clone(),
            );
            state.consensus_state = ConsensusState::InProgress {
                my_proposal: ObservedUpdate {
                    author: self.my_addr,
                    observed: observed.clone(),
                    signature,
                },
                abort_handle_wrapper: QuorumCertProcessGuard::new(abort_handle),
            };
            info!("[JWK] update observed, update={:?}", observed);
        }

        Ok(())
    }

    /// Extract (sourceType, sourceId) from gravity:// issuer URI
    /// Handles both formats:
    /// - Full URI: "gravity://0/1/events?portal=..."
    /// - Simplified: "gravity://0/1"
    fn extract_source_key(issuer: &Issuer) -> Option<(u32, u64)> {
        let issuer_str = String::from_utf8(issuer.clone()).ok()?;
        if !issuer_str.starts_with("gravity://") {
            return None;
        }
        let rest = &issuer_str[10..]; // skip "gravity://"
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 2 {
            let source_type: u32 = parts[0].parse().ok()?;
            // Handle case where source_id might have query params attached
            let source_id: u64 = parts[1].split('?').next()?.parse().ok()?;
            Some((source_type, source_id))
        } else {
            None
        }
    }

    /// Invoked on start, or on on-chain JWK updated event.
    /// NOTE(Gravity): Modified for incremental update model - only updates entries
    /// that are present in on_chain_state, does not delete missing entries.
    pub fn reset_with_on_chain_state(&mut self, on_chain_state: AllProvidersJWKs) -> Result<()> {
        info!(
            epoch = self.epoch_state.epoch,
            "reset_with_on_chain_state starting."
        );

        // NOTE(Gravity): Commented out delete logic for incremental update model.
        // The new design from gravity-reth sends only entries that had DataRecorded events,
        // not the complete set. Missing entries means "no update", not "deleted".
        // Keeping this commented for easier upstream merge comparison.
        //
        // let onchain_issuer_set: HashSet<Issuer> = on_chain_state
        //     .entries
        //     .iter()
        //     .map(|entry| entry.issuer.clone())
        //     .collect();
        // let local_issuer_set: HashSet<Issuer> = self.states_by_issuer.keys().cloned().collect();
        //
        // for issuer in local_issuer_set.difference(&onchain_issuer_set) {
        //     info!(
        //         epoch = self.epoch_state.epoch,
        //         op = "delete",
        //         issuer = issuer.clone(),
        //         "reset_with_on_chain_state"
        //     );
        // }
        //
        // self.states_by_issuer
        //     .retain(|issuer, _| onchain_issuer_set.contains(issuer));

        for on_chain_provider_jwks in on_chain_state.entries {
            let incoming_issuer = on_chain_provider_jwks.issuer.clone();

            // Match by source key to handle issuer format differences
            // Aptos uses: gravity://0/1/events?portal=...
            // Reth uses:  gravity://0/1
            let source_key = Self::extract_source_key(&incoming_issuer);
            let matching_local_issuer = source_key.and_then(|key| {
                self.states_by_issuer
                    .keys()
                    .find(|local| Self::extract_source_key(local) == Some(key))
                    .cloned()
            });

            // Use local format if match found, otherwise use incoming
            let target_issuer = match &matching_local_issuer {
                Some(local) => local.clone(),
                None => {
                    // Log error if this is a gravity:// source with no local match
                    if source_key.is_some() {
                        error!(
                            epoch = self.epoch_state.epoch,
                            incoming_issuer = String::from_utf8_lossy(&incoming_issuer).to_string(),
                            source_key = ?source_key,
                            "No matching local issuer found for gravity:// source"
                        );
                    }
                    incoming_issuer.clone()
                },
            };

            let locally_cached = self
                .states_by_issuer
                .get(&target_issuer)
                .and_then(|s| s.on_chain.as_ref());

            // Compare by version for gravity:// sources, by content otherwise
            let is_same = match (locally_cached, source_key) {
                (Some(cached), Some(_)) => cached.version >= on_chain_provider_jwks.version,
                (Some(cached), None) => cached == &on_chain_provider_jwks,
                (None, _) => false,
            };

            if is_same {
                info!(
                    epoch = self.epoch_state.epoch,
                    op = "no-op",
                    issuer = String::from_utf8_lossy(&target_issuer).to_string(),
                    "reset_with_on_chain_state"
                );
            } else {
                // Update with local issuer format preserved
                let mut updated_jwks = on_chain_provider_jwks.clone();
                updated_jwks.issuer = target_issuer.clone();

                let old_value = self
                    .states_by_issuer
                    .insert(target_issuer.clone(), PerProviderState::new(updated_jwks));
                let op = if old_value.is_some() {
                    "update"
                } else {
                    "insert"
                };
                info!(
                    epoch = self.epoch_state.epoch,
                    op = op,
                    issuer = String::from_utf8_lossy(&target_issuer).to_string(),
                    "reset_with_on_chain_state"
                );
            }
        }
        info!(
            epoch = self.epoch_state.epoch,
            "reset_with_on_chain_state finished."
        );
        Ok(())
    }

    pub fn process_peer_request(&mut self, rpc_req: IncomingRpcRequest) -> Result<()> {
        let IncomingRpcRequest {
            msg,
            mut response_sender,
            ..
        } = rpc_req;
        match msg {
            JWKConsensusMsg::ObservationRequest(request) => {
                let recovery =
                    Self::extract_source_key(&request.issuer).map(|_| oracle_recovery::current());
                if recovery.as_ref().is_some_and(|r| {
                    r.generation != self.applied_recovery_generation || r.pending_commit.is_some()
                }) {
                    response_sender.send(Err(anyhow!("Oracle recovery progress is not applied")));
                    return Ok(());
                }
                let nonce = recovery.as_ref().and_then(|r| {
                    Self::extract_source_key(&request.issuer)
                        .and_then(|source| r.committed_nonce(source))
                });
                let state = self.states_by_issuer.entry(request.issuer).or_default();
                let response: Result<JWKConsensusMsg> = match &state.consensus_state {
                    ConsensusState::NotStarted => Err(anyhow!("observed update unavailable")),
                    ConsensusState::InProgress { my_proposal, .. }
                    | ConsensusState::Finished { my_proposal, .. } => {
                        if nonce.is_some_and(|n| {
                            n.checked_add(1) != Some(u128::from(my_proposal.observed.version))
                        }) {
                            Err(anyhow!("Oracle proposal is behind persisted progress"))
                        } else {
                            Ok(JWKConsensusMsg::ObservationResponse(
                                ObservedUpdateResponse {
                                    epoch: self.epoch_state.epoch,
                                    update: my_proposal.clone(),
                                },
                            ))
                        }
                    },
                };
                response_sender.send(response);
                Ok(())
            },
            _ => {
                bail!("unexpected rpc: {}", msg.name());
            },
        }
    }

    /// Triggered once the `update_certifier` produced a quorum-certified update.
    pub fn process_quorum_certified_update(&mut self, update: QuorumCertifiedUpdate) -> Result<()> {
        let issuer = update.update.issuer.clone();
        let recovery = Self::extract_source_key(&issuer).map(|_| oracle_recovery::current());
        ensure!(
            recovery
                .as_ref()
                .is_none_or(|r| r.generation == self.applied_recovery_generation
                    && r.pending_commit.is_none()),
            "Oracle recovery progress is not applied"
        );
        if let Some(nonce) = recovery.as_ref().and_then(|r| {
            Self::extract_source_key(&issuer).and_then(|source| r.committed_nonce(source))
        }) {
            ensure!(
                nonce.checked_add(1) == Some(u128::from(update.update.version)),
                "Oracle certificate is behind persisted progress"
            );
        }
        info!(
            epoch = self.epoch_state.epoch,
            issuer = String::from_utf8(issuer.clone()).ok(),
            version = update.update.version,
            "JWKManager processing certified update."
        );
        let state = self.states_by_issuer.entry(issuer.clone()).or_default();
        match &state.consensus_state {
            ConsensusState::InProgress { my_proposal, .. } => {
                ensure!(
                    update.update == my_proposal.observed,
                    "QC update does not match the current proposal for issuer {:?}",
                    String::from_utf8_lossy(&issuer)
                );

                //TODO: counters
                let txn = ValidatorTransaction::ObservedJWKUpdate(update.clone());
                let vtxn_guard =
                    self.vtxn_pool
                        .put(Topic::JWK_CONSENSUS(issuer.clone()), Arc::new(txn), None);
                state.consensus_state = ConsensusState::Finished {
                    vtxn_guard,
                    my_proposal: my_proposal.clone(),
                    quorum_certified: update.clone(),
                };
                info!(
                    epoch = self.epoch_state.epoch,
                    issuer = String::from_utf8(issuer).ok(),
                    version = update.update.version,
                    "certified update accepted."
                );
                Ok(())
            },
            _ => Err(anyhow!(
                "qc update not expected for issuer {:?} in state {}",
                String::from_utf8(issuer.clone()),
                state.consensus_state.name()
            )),
        }
    }
}

/// An instance of this resource is created when `JWKManager` starts the QC update building process for an issuer.
/// Then `JWKManager` needs to hold it. Once this resource is dropped, the corresponding QC update process will be cancelled.
#[derive(Clone, Debug)]
pub struct QuorumCertProcessGuard {
    handle: AbortHandle,
}

impl QuorumCertProcessGuard {
    pub fn new(handle: AbortHandle) -> Self {
        Self { handle }
    }

    #[cfg(test)]
    pub fn dummy() -> Self {
        let (handle, _) = AbortHandle::new_pair();
        Self { handle }
    }
}

impl Drop for QuorumCertProcessGuard {
    fn drop(&mut self) {
        let QuorumCertProcessGuard { handle } = self;
        handle.abort();
    }
}

#[derive(Debug, Clone)]
pub enum ConsensusState {
    NotStarted,
    InProgress {
        my_proposal: ObservedUpdate,
        abort_handle_wrapper: QuorumCertProcessGuard,
    },
    Finished {
        vtxn_guard: TxnGuard,
        my_proposal: ObservedUpdate,
        quorum_certified: QuorumCertifiedUpdate,
    },
}

impl PartialEq for ConsensusState {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ConsensusState::NotStarted, ConsensusState::NotStarted) => true,
            (
                ConsensusState::InProgress {
                    my_proposal: update_0,
                    ..
                },
                ConsensusState::InProgress {
                    my_proposal: update_1,
                    ..
                },
            ) if update_0 == update_1 => true,
            (
                ConsensusState::Finished {
                    my_proposal: update_0,
                    ..
                },
                ConsensusState::Finished {
                    my_proposal: update_1,
                    ..
                },
            ) if update_0 == update_1 => true,
            _ => false,
        }
    }
}

impl Eq for ConsensusState {}

impl ConsensusState {
    pub fn name(&self) -> &str {
        match self {
            ConsensusState::NotStarted => "NotStarted",
            ConsensusState::InProgress { .. } => "InProgress",
            ConsensusState::Finished { .. } => "Finished",
        }
    }

    #[cfg(test)]
    pub fn my_proposal_cloned(&self) -> ObservedUpdate {
        match self {
            ConsensusState::InProgress { my_proposal, .. }
            | ConsensusState::Finished { my_proposal, .. } => my_proposal.clone(),
            _ => panic!("my_proposal unavailable"),
        }
    }
}

impl Default for ConsensusState {
    fn default() -> Self {
        Self::NotStarted
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PerProviderState {
    pub on_chain: Option<ProviderJWKs>,
    pub observed: Option<Vec<JWKMoveStruct>>,
    pub consensus_state: ConsensusState,
}

impl PerProviderState {
    pub fn new(provider_jwks: ProviderJWKs) -> Self {
        Self {
            on_chain: Some(provider_jwks),
            observed: None,
            consensus_state: ConsensusState::NotStarted,
        }
    }

    pub fn on_chain_version(&self) -> u64 {
        self.on_chain
            .as_ref()
            .map_or(0, |provider_jwks| provider_jwks.version)
    }

    fn refresh_committed_oracle_progress(&mut self, issuer: &Issuer, nonce: u128) -> Result<()> {
        let cached_nonce = self.convert_oracle_nonce()?;
        ensure!(
            nonce >= cached_nonce,
            "Persisted Oracle progress {nonce} is behind subscriber progress {cached_nonce}"
        );
        if nonce > cached_nonce {
            let version = u64::try_from(nonce)
                .context("Committed Oracle nonce exceeds the JWK version range")?;
            *self = Self::new(ProviderJWKs {
                issuer: issuer.clone(),
                version,
                jwks: vec![JWKMoveStruct {
                    variant: MoveAny {
                        type_name: "nonce".to_string(),
                        data: nonce.to_be_bytes().to_vec(),
                    },
                }],
            });
        }
        Ok(())
    }

    pub fn convert_oracle_nonce(&self) -> anyhow::Result<u128> {
        let provider_jwks = match self.on_chain.as_ref() {
            Some(jwks) => jwks,
            None => return Ok(0),
        };

        let jwk = provider_jwks
            .jwks
            .first()
            .ok_or_else(|| anyhow::anyhow!("No JWK entries to convert oracle nonce"))?;

        let data = jwk.variant.data.as_slice();
        let bytes: [u8; 16] = data
            .try_into()
            .map_err(|_| anyhow::anyhow!("Oracle nonce payload must be 16 bytes"))?;

        Ok(u128::from_be_bytes(bytes))
    }
}

#[cfg(test)]
pub mod tests;
