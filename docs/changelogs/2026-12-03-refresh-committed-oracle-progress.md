# Refresh committed Oracle progress before signing

Gravity SDK #856 observes an Oracle subscriber that still has old progress after same-epoch recovery. A relayer observation can contain a fresh message while the subscriber signs an older proposal version.

Before handling a nonce-bearing Oracle observation, JWK consensus refreshes that source's progress from the committed Oracle snapshot. Progress only moves forward. An unavailable or older snapshot blocks the proposal. HTTPS JWK observations continue through their existing path. The Gravity SDK adapter resolves this snapshot to its persisted execution checkpoint.

The SDK integration test compares recovery without a subscriber notification with a regular commit, and covers an unavailable snapshot, repeated recovery and older progress.
