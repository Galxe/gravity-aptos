# Refresh committed Oracle progress before signing

Gravity SDK #856 observes an Oracle subscriber that still has old progress after same-epoch recovery. A relayer observation can contain a fresh message while the subscriber signs an older proposal version.

Before handling a nonce-bearing Oracle observation, JWK consensus refreshes that source's progress from the committed Oracle snapshot. Progress only moves forward. An unavailable or older snapshot blocks the proposal. HTTPS JWK observations continue through their existing path. The Gravity SDK adapter resolves this snapshot to its persisted execution checkpoint.

The SDK integration test compares recovery without a subscriber notification with a regular commit, and covers an unavailable snapshot, repeated recovery and older progress.

JWK consensus accepts a quorum certificate only when the issuer, version, and JWK payload match the current proposal. A stale result leaves the current proposal in progress and the validator transaction pool unchanged.

On Gravity Dev, `cargo test --locked --offline -p aptos-jwk-consensus -j 6` passed all three unit tests. The new regression checks a queued older certificate, a queued certificate with the same version and a different payload, and acceptance of the matching certificate. The focused test failed on the original code and also failed when the guard compared versions alone.
