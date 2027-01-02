# MondayV3 Foundry seam

`monday-export-manifests` writes a `monday-foundry-seam/v3` bundle.
`manifest-index.json` records the SHA-256, record count and completeness of each domain file.
The seven domains cover 24 source types across Market, Opportunity, Strategy, Trading, Risk, Research and Operations.
Pass `--sources-dir` a directory of JSON files with records grouped by source type under `records`.

The consumer in `monday-foundry-solution/lib/seam-index.mjs` still expects v1.
Wave 2B tracks its migration to v3. Keep v3 bundles out of the v1 importer.

`monday-executor poll-v3` reloads an explicit `--token-file` each poll, even when `FOUNDRY_TOKEN` is set.
Foundry receives the observed configuration digest as `payloadDigest`.
The local receipt stores a separate `evidenceDigest` over the redacted execution and readback evidence.
`replay-v3-receipt` verifies that digest before resuming Foundry writes. It never runs host commands.
