# Independent admission for forward CEX replay

The [offline example](../../rust_hft/market-core/runtime/examples/monday-cex-replay/main.rs) runs one approved, single-symbol simulation.
The replay uses receive time and a virtual ledger. It has no order gateway.
A receipt does not authorize trading or establish independent research performance.

| Request schema | UTC window | Host inputs |
| --- | --- | --- |
| `monday.cex_replay.request.v1` | End at or before `2026-08-31T00:00:00Z` | Request and tape only |
| `monday.cex_replay.forward_request.v1` | Start at or after `2027-01-02T00:00:00Z` and finish before or at admission | Request, tape and detached permit |

The forward floor leaves a full day after December's protected windows.
Both formats require a positive duration of at most 24 hours.
The forward format uses millisecond-aligned microsecond boundaries and permits up to 30 seconds of simulated latency.
Every receive and exchange timestamp must fall inside `[fromUs, toUs)`.
The host uses the system clock only to check whether the forward window has closed.

## Outside the host

1. Freeze the research plan and comparison before the first observation.
2. After both windows close, independently review the actual tapes, their provenance and every relevant protected window.
3. Recheck the current study, split, authorizations, review status and engine pin in MondayV3 before each invocation.
4. Give the offline host only the exact reviewed bytes. Keep its executable in operator-controlled, immutable staging.

The permit establishes an offline signature over the request, engine, frozen comparison and independent audit.
The host cannot observe later policy changes, check grant revocations or inspect the external audit.
The caller must stop if any upstream authorization changes.

## Build and verify

Forward execution requires Linux with a readable `/proc/self/exe` handle to the running image.
Other platforms and Linux hosts without that handle reject forward requests before opening the tape.
Historical replay remains portable and does not read the executable.

Pin the independent reviewer's 32-byte Ed25519 public key as 64 lowercase hexadecimal characters at compile time.
Use a dedicated research key. Keep private keys outside this build and the replay environment.

```sh
MONDAY_CEX_FORWARD_PUBLIC_KEY_HEX="$REVIEWER_PUBLIC_KEY_HEX" \
  cargo build --manifest-path rust_hft/Cargo.toml -p hft-runtime --locked \
  --no-default-features --features deterministic-replay,strategy-formula --example monday-cex-replay
```

An absent or invalid pin disables forward admission. Changing the environment at invocation cannot override the compiled pin.
For key rotation, rebuild the executable, retire the previous binary pin and require permits for the new executable digest.

Use a regular UTF-8 JSON object of at most 4096 bytes.
Each field appears exactly once. The host rejects extra fields.

| Field | Value |
| --- | --- |
| `schema` | `monday.cex_replay.forward_permit.v1` |
| `requestSha256` | SHA-256 of the exact request bytes, including any final newline |
| `engineSha256` | SHA-256 of the running executable |
| `replicationDigest` | Digest of the frozen four-run comparison |
| `auditDigest` | Digest of independent input review evidence |
| `signatureHex` | 64-byte Ed25519 signature, encoded as 128 lowercase hexadecimal characters |

Encode each digest as 64 lowercase hexadecimal characters.
The signed ASCII message contains the following five **values** in order.
Each line ends with one LF byte, including the final line.

```text
monday.cex_replay.forward_permit.v1
<requestSha256>
<engineSha256>
<replicationDigest>
<auditDigest>
```

The worker invokes the host as `monday-cex-replay REQUEST.json TAPE.ndjson.gz FORWARD_PERMIT.json`.
The host verifies the signature and request and engine digests before opening the tape.
It checks the tape digest against the signed request before decoding any market events.
The forward receipt adds `forwardPermitSha256`, the SHA-256 of the original permit bytes.
Retain that file with the exact request and host receipt. Historical receipts keep their original shape.
