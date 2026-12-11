# Track persisted Oracle progress by source

Gravity SDK publishes an Oracle delivery to JWK consensus after the execution
layer acknowledges persistence. The JWK manager selects the next proposal
version from in-memory progress keyed by source type and source ID. Legacy
last-value notifications can coalesce without dropping durable source progress.

During startup or replay the SDK reads one snapshot at a persisted execution
height. The JWK manager acknowledges its application before it signs, replies
with votes, or accepts Oracle QCs for that recovery generation. Newer live
deltas are retained when the snapshot completes. HTTPS JWK events keep their
existing subscription path.
