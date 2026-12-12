# Consume durable per-source Oracle progress

A JWK manager subscribes to the latest complete nonce map. A slow consumer or
a newly started epoch needs only the latest value. A persisted event retires
the previous proposal and its pool guard even when no new observation arrives.
Only sources in the current persistence batch pause. During recovery every
manager waits for its own application of the current generation.

The SDK reads the recovery snapshot, supplies the checkpoint and publishes
ordered live deltas. A delta newer than a snapshot survives the merge. HTTPS
JWKs keep their existing event path. Certificates have to match the complete
current proposal, including the payload when the version is reused.

## Verification

E2E Required: yes. Gravity Dev passed all three aptos-jwk-consensus tests
and Clippy with incompatible_msrv denied. The Oracle test exercises stale
certificates, idle cleanup, two-source isolation, a late snapshot and a
superseded generation. The SDK integration run covers real validator votes,
recovery and callback delivery.

Roll out with the matching SDK pin. No historical contract or network
configuration changes are included.
