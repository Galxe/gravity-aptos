// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

//! Generic consensus-layer hardfork framework.
//!
//! Modeled after reth's `ChainHardforks` + `ForkCondition` pattern.
//! Consensus-layer forks activate based on **epoch** or **timestamp**.
//!
//! # Architecture
//!
//! ```text
//! ┌────────────────────────────┐
//! │  node startup (gravity-sdk)│  Maps genesis config fields → ForkCondition
//! ├────────────────────────────┤
//! │  ConsensusHardfork enum    │  Definition: add variants for new forks
//! ├────────────────────────────┤
//! │  ConsensusHardforks        │  Runtime: HashMap<Fork, ForkCondition>
//! │  + is_active_at_epoch()    │  Query API
//! └────────────────────────────┘
//! ```
//!
//! This crate provides the fork identifiers, activation conditions, and the
//! global query API. It deliberately does NOT hardcode any `genesis.json`
//! field names: mapping a genesis field to a [`ForkCondition`] lives on the
//! node side (gravity-sdk), which owns genesis parsing. Keeping that mapping
//! in one place keeps each fork's activation decision in a single location.
//!
//! # Usage
//!
//! At node startup, build a [`ConsensusHardforks`], register each fork's
//! activation condition with [`ConsensusHardforks::insert`], and call
//! [`init_consensus_hardforks`] once. Then use
//! [`is_consensus_fork_active_at_epoch`] anywhere in consensus code.
//!
//! ```ignore
//! let mut hardforks = ConsensusHardforks::new();
//! if let Some(ts_secs) = genesis_alpha_time {
//!     hardforks.insert(
//!         ConsensusHardfork::ConsensusAlpha,
//!         ForkCondition::Timestamp(ts_secs * 1_000_000),
//!     );
//! }
//! init_consensus_hardforks(hardforks);
//! ```

use std::collections::HashMap;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Fork identifiers
// ---------------------------------------------------------------------------

/// Consensus-layer hardfork identifiers.
///
/// To add a new hardfork, simply add a new variant here and register its
/// activation condition from genesis config at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConsensusHardfork {
    /// Consensus Alpha hardfork.
    /// Activates `epoch_block_info` field in `BlockInfo` BCS serialization.
    /// Before this fork: 7-field format. After: 8-field format.
    ConsensusAlpha,
    /// Conservative DKG rounding, selected by the persistent session creation time.
    /// Independent of Alpha; absent registration keeps legacy transcript semantics.
    ConsensusDkgRounding,
}

impl std::fmt::Display for ConsensusHardfork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConsensusHardfork::ConsensusAlpha => write!(f, "ConsensusAlpha"),
            ConsensusHardfork::ConsensusDkgRounding => write!(f, "ConsensusDkgRounding"),
        }
    }
}

// ---------------------------------------------------------------------------
// Fork conditions
// ---------------------------------------------------------------------------

/// Activation condition for a consensus hardfork.
///
/// Supports two activation dimensions:
/// - **Timestamp** (microseconds) — matches `BlockInfo.timestamp_usecs`
/// - **Epoch** — matches `BlockInfo.epoch`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkCondition {
    /// Activated at a specific timestamp in microseconds (inclusive).
    Timestamp(u64),
    /// Activated at a specific epoch number (inclusive).
    Epoch(u64),
    /// Never activated.
    Never,
}

impl ForkCondition {
    /// Returns `true` if this condition is satisfied at the given timestamp (microseconds).
    /// Only evaluates `Timestamp` conditions; `Epoch` conditions return `false`.
    pub fn is_active_at_timestamp(&self, timestamp_usecs: u64) -> bool {
        match self {
            ForkCondition::Timestamp(activation) => timestamp_usecs >= *activation,
            _ => false,
        }
    }

    /// Returns `true` if this condition is satisfied at the given epoch.
    /// Only evaluates `Epoch` conditions; `Timestamp` conditions return `false`.
    pub fn is_active_at_epoch(&self, epoch: u64) -> bool {
        match self {
            ForkCondition::Epoch(activation) => epoch >= *activation,
            _ => false,
        }
    }

    /// Returns `true` if this fork transitions exactly at the given timestamp.
    pub fn transitions_at_timestamp(&self, timestamp_usecs: u64) -> bool {
        match self {
            ForkCondition::Timestamp(activation) => timestamp_usecs == *activation,
            _ => false,
        }
    }

    /// Returns `true` if this fork transitions exactly at the given epoch.
    pub fn transitions_at_epoch(&self, epoch: u64) -> bool {
        match self {
            ForkCondition::Epoch(activation) => epoch == *activation,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Hardfork container
// ---------------------------------------------------------------------------

/// Container for all consensus-layer hardfork configurations.
///
/// Initialized once at startup from genesis config, then stored in a global
/// [`OnceLock`] for lock-free reads throughout the node's lifetime.
#[derive(Clone, Debug)]
pub struct ConsensusHardforks {
    forks: HashMap<ConsensusHardfork, ForkCondition>,
}

impl ConsensusHardforks {
    /// Create an empty hardforks container (all forks default to `Never`).
    pub fn new() -> Self {
        Self {
            forks: HashMap::new(),
        }
    }

    /// Register a hardfork with its activation condition.
    pub fn insert(&mut self, fork: ConsensusHardfork, condition: ForkCondition) {
        self.forks.insert(fork, condition);
    }

    /// Check if a hardfork is active at the given timestamp (microseconds).
    /// Only matches `ForkCondition::Timestamp` conditions.
    pub fn is_active(&self, fork: ConsensusHardfork, timestamp_usecs: u64) -> bool {
        self.forks
            .get(&fork)
            .map_or(false, |c| c.is_active_at_timestamp(timestamp_usecs))
    }

    /// Check if a hardfork is active at the given epoch.
    /// Only matches `ForkCondition::Epoch` conditions.
    pub fn is_active_at_epoch(&self, fork: ConsensusHardfork, epoch: u64) -> bool {
        self.forks
            .get(&fork)
            .map_or(false, |c| c.is_active_at_epoch(epoch))
    }

    /// Get the activation condition for a hardfork.
    /// Returns `ForkCondition::Never` if the fork is not registered.
    pub fn condition(&self, fork: ConsensusHardfork) -> ForkCondition {
        self.forks
            .get(&fork)
            .copied()
            .unwrap_or(ForkCondition::Never)
    }

    /// Iterate over all registered forks and their conditions.
    pub fn iter(&self) -> impl Iterator<Item = (&ConsensusHardfork, &ForkCondition)> {
        self.forks.iter()
    }
}

impl Default for ConsensusHardforks {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ConsensusHardforks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (fork, condition) in &self.forks {
            match condition {
                ForkCondition::Timestamp(ts) => {
                    writeln!(f, "  {}: timestamp {} us", fork, ts)?
                },
                ForkCondition::Epoch(epoch) => {
                    writeln!(f, "  {}: epoch {}", fork, epoch)?
                },
                ForkCondition::Never => writeln!(f, "  {}: never", fork)?,
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Global access
// ---------------------------------------------------------------------------

/// Global consensus hardforks configuration.
/// Set once at node startup via [`init_consensus_hardforks`], read via
/// [`is_consensus_fork_active`] throughout the node's lifetime.
static CONSENSUS_HARDFORKS: OnceLock<ConsensusHardforks> = OnceLock::new();

/// Initialize the global consensus hardforks configuration.
///
/// Must be called exactly once at node startup. Panics if called more than once.
pub fn init_consensus_hardforks(hardforks: ConsensusHardforks) {
    CONSENSUS_HARDFORKS
        .set(hardforks)
        .expect("consensus hardforks already initialized");
}

/// Query whether a consensus hardfork is active at the given timestamp (microseconds).
///
/// Returns `false` if hardforks have not been initialized yet, or if the
/// specified fork is not registered.
pub fn is_consensus_fork_active(fork: ConsensusHardfork, timestamp_usecs: u64) -> bool {
    CONSENSUS_HARDFORKS
        .get()
        .map_or(false, |h| h.is_active(fork, timestamp_usecs))
}

/// Query whether a consensus hardfork is active at the given epoch.
///
/// Returns `false` if hardforks have not been initialized yet, or if the
/// specified fork is not registered or uses a different condition type.
pub fn is_consensus_fork_active_at_epoch(fork: ConsensusHardfork, epoch: u64) -> bool {
    CONSENSUS_HARDFORKS
        .get()
        .map_or(false, |h| h.is_active_at_epoch(fork, epoch))
}

/// Get a reference to the global consensus hardforks, if initialized.
pub fn consensus_hardforks() -> Option<&'static ConsensusHardforks> {
    CONSENSUS_HARDFORKS.get()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dkg_rounding_timestamp_is_independent_and_defaults_to_never() {
        let mut hardforks = ConsensusHardforks::new();
        let dkg = ConsensusHardfork::ConsensusDkgRounding;
        assert_eq!(hardforks.condition(dkg), ForkCondition::Never);
        assert!(!hardforks.is_active(dkg, u64::MAX));
        hardforks.insert(ConsensusHardfork::ConsensusAlpha, ForkCondition::Timestamp(0));
        assert!(!hardforks.is_active(dkg, u64::MAX));
        hardforks.insert(dkg, ForkCondition::Epoch(0));
        assert!(!hardforks.is_active(dkg, u64::MAX));
        hardforks.insert(dkg, ForkCondition::Timestamp(1_000_000));
        assert!(!hardforks.is_active(dkg, 999_999));
        assert!(hardforks.is_active(dkg, 1_000_000));
        assert!(hardforks.is_active(dkg, 1_000_001));
    }

    #[test]
    fn test_fork_condition_timestamp() {
        let cond = ForkCondition::Timestamp(1_000_000);
        assert!(!cond.is_active_at_timestamp(999_999));
        assert!(cond.is_active_at_timestamp(1_000_000));
        assert!(cond.is_active_at_timestamp(1_000_001));
        assert!(!cond.transitions_at_timestamp(999_999));
        assert!(cond.transitions_at_timestamp(1_000_000));
        assert!(!cond.transitions_at_timestamp(1_000_001));
    }

    #[test]
    fn test_fork_condition_never() {
        let cond = ForkCondition::Never;
        assert!(!cond.is_active_at_timestamp(0));
        assert!(!cond.is_active_at_timestamp(u64::MAX));
    }

    #[test]
    fn test_consensus_hardforks_container_epoch() {
        let mut hardforks = ConsensusHardforks::new();
        hardforks.insert(
            ConsensusHardfork::ConsensusAlpha,
            ForkCondition::Epoch(100),
        );

        assert!(!hardforks.is_active_at_epoch(ConsensusHardfork::ConsensusAlpha, 99));
        assert!(hardforks.is_active_at_epoch(ConsensusHardfork::ConsensusAlpha, 100));
        assert!(hardforks.is_active_at_epoch(ConsensusHardfork::ConsensusAlpha, 101));

        assert_eq!(
            hardforks.condition(ConsensusHardfork::ConsensusAlpha),
            ForkCondition::Epoch(100)
        );
    }

    #[test]
    fn test_unregistered_fork_returns_never() {
        let hardforks = ConsensusHardforks::new();
        assert_eq!(
            hardforks.condition(ConsensusHardfork::ConsensusAlpha),
            ForkCondition::Never
        );
        assert!(!hardforks.is_active(ConsensusHardfork::ConsensusAlpha, 0));
        assert!(!hardforks.is_active(ConsensusHardfork::ConsensusAlpha, u64::MAX));
        assert!(!hardforks.is_active_at_epoch(ConsensusHardfork::ConsensusAlpha, 0));
        assert!(!hardforks.is_active_at_epoch(ConsensusHardfork::ConsensusAlpha, u64::MAX));
    }

    #[test]
    fn test_fork_condition_epoch() {
        let cond = ForkCondition::Epoch(10);
        assert!(!cond.is_active_at_epoch(9));
        assert!(cond.is_active_at_epoch(10));
        assert!(cond.is_active_at_epoch(11));
        assert!(!cond.transitions_at_epoch(9));
        assert!(cond.transitions_at_epoch(10));
        assert!(!cond.transitions_at_epoch(11));
        // Epoch condition should NOT respond to timestamp queries
        assert!(!cond.is_active_at_timestamp(10));
        assert!(!cond.is_active_at_timestamp(u64::MAX));
    }

    #[test]
    fn test_timestamp_condition_does_not_match_epoch() {
        let cond = ForkCondition::Timestamp(1_000_000);
        // Timestamp condition should NOT respond to epoch queries
        assert!(!cond.is_active_at_epoch(1_000_000));
        assert!(!cond.is_active_at_epoch(u64::MAX));
    }

    #[test]
    fn test_never_condition_for_epoch() {
        let cond = ForkCondition::Never;
        assert!(!cond.is_active_at_epoch(0));
        assert!(!cond.is_active_at_epoch(u64::MAX));
    }
}
