// Copyright © Aptos Foundation
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::{
    account_address::AccountAddress,
    on_chain_config::randomness_config::{ConfigV1, ConfigV2},
    validator_verifier::ValidatorConsensusInfoMoveStruct,
};
use api_types::on_chain_config::consensus_hardfork::ForkCondition;
use aptos_crypto::Uniform;
use rand::{rngs::StdRng, SeedableRng};

fn metadata_and_keys(dealer_epoch: u64, fast: bool) -> (DKGSessionMetadata, Vec<PrivateKey>) {
    let mut rng = StdRng::from_seed([0x42; 32]);
    let stakes = [1_000_000, 1_000_000, 700_000, 1_300_000];
    let keys = (0..stakes.len())
        .map(|_| PrivateKey::generate(&mut rng))
        .collect::<Vec<_>>();
    let validators = stakes
        .iter()
        .enumerate()
        .map(|(i, &stake)| {
            ValidatorConsensusInfoMoveStruct::from(ValidatorConsensusInfo::new(
                AccountAddress::new([i as u8; 32]),
                bls12381::PublicKey::from(&keys[i]),
                stake,
            ))
        })
        .collect::<Vec<_>>();
    let config = if fast {
        OnChainRandomnessConfig::V2(ConfigV2::default())
    } else {
        OnChainRandomnessConfig::V1(ConfigV1::default())
    };
    (
        DKGSessionMetadata {
            dealer_epoch,
            randomness_config: config.into(),
            dealer_validator_set: validators.clone(),
            target_validator_set: validators,
        },
        keys,
    )
}

#[test]
fn session_rounding_defaults_to_legacy_and_uses_persistent_creation_time() {
    let mut forks = ConsensusHardforks::new();
    assert_eq!(
        rounding_version_for_session(u64::MAX, None),
        RoundingVersion::Legacy,
    );
    assert_eq!(
        rounding_version_for_session(u64::MAX, Some(&forks)),
        RoundingVersion::Legacy,
    );
    // Alpha or an epoch cannot accidentally activate this separate timestamp gate.
    forks.insert(
        ConsensusHardfork::ConsensusAlpha,
        ForkCondition::Timestamp(0),
    );
    forks.insert(
        ConsensusHardfork::ConsensusDkgRounding,
        ForkCondition::Epoch(0),
    );
    assert_eq!(
        rounding_version_for_session(u64::MAX, Some(&forks)),
        RoundingVersion::Legacy,
    );
    forks.insert(
        ConsensusHardfork::ConsensusDkgRounding,
        ForkCondition::Timestamp(10),
    );
    assert_eq!(
        rounding_version_for_session(9, Some(&forks)),
        RoundingVersion::Legacy,
    );
    assert_eq!(
        rounding_version_for_session(10, Some(&forks)),
        RoundingVersion::Conservative,
    );
    assert_eq!(
        rounding_version_for_session(11, Some(&forks)),
        RoundingVersion::Conservative,
    );
}

#[test]
fn legacy_transcript_recovers_after_rounding_activation() {
    let mut forks = ConsensusHardforks::new();
    forks.insert(
        ConsensusHardfork::ConsensusDkgRounding,
        ForkCondition::Timestamp(10),
    );
    for fast in [false, true] {
        // Deliberately unrelated to the timestamp boundary: choosing by epoch
        // would reinterpret this legacy session after restart.
        let (metadata, keys) = metadata_and_keys(500, fast);
        let original =
            RealDKG::new_public_params_with_rounding_version(&metadata, RoundingVersion::Legacy);
        assert_eq!(original.pvss_config.wconfig.get_threshold_weight(), 4);
        assert_eq!(
            original
                .pvss_config
                .rounding_summary
                .output
                .validator_weights,
            vec![1, 1, 1, 1],
        );
        let mut rng = StdRng::from_seed([0x31; 32]);
        let secret = <RealDKG as DKGTrait>::InputSecret::generate(&mut rng);
        // A real cryptographic transcript produced by the unchanged legacy algorithm,
        // not a mocked metadata/threshold fixture.
        let transcript = RealDKG::generate_transcript(&mut rng, &original, &secret, 0, &keys[0]);
        RealDKG::verify_transcript(&original, &transcript).unwrap();
        let session = crate::dkg::DKGSessionState {
            metadata,
            start_time_us: 9,
            transcript: bcs::to_bytes(&transcript).unwrap(),
        };
        let encoded = bcs::to_bytes(&session).unwrap();
        let restored: crate::dkg::DKGSessionState = bcs::from_bytes(&encoded).unwrap();
        assert_eq!(bcs::to_bytes(&restored).unwrap(), encoded);
        let recovered = RealDKG::new_public_params_with_rounding_version(
            &restored.metadata,
            rounding_version_for_session(restored.start_time_us, Some(&forks)),
        );
        assert_eq!(original.pvss_config, recovered.pvss_config);
        let transcript: Transcripts = bcs::from_bytes(&restored.transcript).unwrap();
        RealDKG::verify_transcript(&recovered, &transcript).unwrap();
        let shares = keys
            .iter()
            .enumerate()
            .map(|(i, key)| {
                let decrypt_key = maybe_dk_from_bls_sk(key).unwrap();
                let (share, _) = RealDKG::decrypt_secret_share_from_transcript(
                    &recovered,
                    &transcript,
                    i as u64,
                    &decrypt_key,
                )
                .unwrap();
                (i as u64, share)
            })
            .collect();
        assert_eq!(
            RealDKG::reconstruct_secret_from_shares(&recovered, shares).unwrap(),
            RealDKG::dealt_secret_from_input(&original, &secret),
        );
    }
}

#[test]
fn conservative_slow_only_session_recovers_and_three_validators_reconstruct() {
    assert_conservative_slow_path_recovers(false);
}

#[test]
fn conservative_v2_session_recovers_and_three_validators_reconstruct_on_slow_path() {
    // The SDK does not enable fast randomness at runtime, even when V2 session
    // metadata includes a fast transcript. Reconstruction must use only slow shares.
    assert_conservative_slow_path_recovers(true);
}

fn assert_conservative_slow_path_recovers(fast: bool) {
    let mut forks = ConsensusHardforks::new();
    forks.insert(
        ConsensusHardfork::ConsensusDkgRounding,
        ForkCondition::Timestamp(10),
    );
    let (metadata, keys) = metadata_and_keys(1, fast);
    let session_start_time_us = 10;
    let version = rounding_version_for_session(session_start_time_us, Some(&forks));
    let params = RealDKG::new_public_params_with_rounding_version(&metadata, version);
    assert_eq!(
        params.pvss_config.rounding_summary.output.validator_weights,
        vec![6, 6, 4, 8],
    );
    assert_eq!(params.pvss_config.wconfig.get_threshold_weight(), 14);
    assert_eq!(params.pvss_config.fast_wconfig.is_some(), fast);
    let mut rng = StdRng::from_seed([0x32; 32]);
    let secret = <RealDKG as DKGTrait>::InputSecret::generate(&mut rng);
    let transcript = RealDKG::generate_transcript(&mut rng, &params, &secret, 0, &keys[0]);
    assert_eq!(transcript.fast.is_some(), fast);
    let session = crate::dkg::DKGSessionState {
        metadata,
        start_time_us: session_start_time_us,
        transcript: bcs::to_bytes(&transcript).unwrap(),
    };
    let restored: crate::dkg::DKGSessionState =
        bcs::from_bytes(&bcs::to_bytes(&session).unwrap()).unwrap();
    let transcript: Transcripts = bcs::from_bytes(&restored.transcript).unwrap();
    let recovered = RealDKG::new_public_params_with_rounding_version(
        &restored.metadata,
        rounding_version_for_session(restored.start_time_us, Some(&forks)),
    );
    assert_eq!(params.pvss_config, recovered.pvss_config);
    assert_eq!(transcript.fast.is_some(), fast);
    RealDKG::verify_transcript(&recovered, &transcript).unwrap();
    for missing in 0..4 {
        let shares = keys
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != missing)
            .map(|(i, key)| {
                let (share, _) = RealDKG::decrypt_secret_share_from_transcript(
                    &recovered,
                    &transcript,
                    i as u64,
                    &maybe_dk_from_bls_sk(key).unwrap(),
                )
                .unwrap();
                assert_eq!(share.fast.is_some(), fast);
                (Player { id: i }, share.main)
            })
            .collect();
        assert_eq!(
            <WTrx as Transcript>::DealtSecretKey::reconstruct(
                &recovered.pvss_config.wconfig,
                &shares,
            ),
            RealDKG::dealt_secret_from_input(&params, &secret),
        );
    }
}

#[test]
fn conservative_fast_path_transcript_recovers() {
    let (metadata, keys) = metadata_and_keys(1, true);
    let mut forks = ConsensusHardforks::new();
    forks.insert(
        ConsensusHardfork::ConsensusDkgRounding,
        ForkCondition::Timestamp(10),
    );
    let params = RealDKG::new_public_params_with_rounding_version(
        &metadata,
        rounding_version_for_session(10, Some(&forks)),
    );
    assert!(params.pvss_config.fast_wconfig.is_some());
    let mut rng = StdRng::from_seed([0x33; 32]);
    let secret = <RealDKG as DKGTrait>::InputSecret::generate(&mut rng);
    let transcript = RealDKG::generate_transcript(&mut rng, &params, &secret, 0, &keys[0]);
    let session = crate::dkg::DKGSessionState {
        metadata,
        start_time_us: 10,
        transcript: bcs::to_bytes(&transcript).unwrap(),
    };
    let restored: crate::dkg::DKGSessionState =
        bcs::from_bytes(&bcs::to_bytes(&session).unwrap()).unwrap();
    let recovered = RealDKG::new_public_params_with_rounding_version(
        &restored.metadata,
        rounding_version_for_session(restored.start_time_us, Some(&forks)),
    );
    assert_eq!(params.pvss_config, recovered.pvss_config);
    let transcript: Transcripts = bcs::from_bytes(&restored.transcript).unwrap();
    assert!(transcript.fast.is_some());
    RealDKG::verify_transcript(&recovered, &transcript).unwrap();
    let shares = keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            let (share, _) = RealDKG::decrypt_secret_share_from_transcript(
                &recovered,
                &transcript,
                i as u64,
                &maybe_dk_from_bls_sk(key).unwrap(),
            )
            .unwrap();
            assert!(share.fast.is_some());
            (i as u64, share)
        })
        .collect();
    // The helper reconstructs and compares both main and fast-path secrets.
    assert_eq!(
        RealDKG::reconstruct_secret_from_shares(&recovered, shares).unwrap(),
        RealDKG::dealt_secret_from_input(&params, &secret),
    );
}
