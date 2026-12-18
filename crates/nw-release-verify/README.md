# nw-release-verify

Checks, offline, that a release's `SHA256SUMS` was signed by a GitHub
repository's release workflow for one release tag. The signature is Sigstore's
keyless kind: the release workflow signs `SHA256SUMS` with `cosign sign-blob`
and publishes the result as `SHA256SUMS.sigstore.json` beside it (see
`docs/releasing.md`, "Checking a release").

It is a library and a small command. Nothing reads the network: the Sigstore
trust root (Fulcio certificate authorities, Rekor log keys, timestamp
authorities) is pinned in `trust/trusted_root.json` and compiled in. The crypto
is pure Rust (RustCrypto's `p256`, `p384`, `sha2`, and `ed25519-dalek`), with
no OpenSSL, no `ring` and no `aws-lc`, so it builds the same for Linux and
Windows.

## What it checks

`verify_sums(sums, bundle, identity, root)` accepts the list only when all of
these hold:

- **Bundle.** A Sigstore bundle, version 0.1, 0.2 or 0.3, with a signature over
  a file, one Fulcio certificate, at least one transparency log entry, and at
  most 8 log entries and 8 timestamps. DSSE attestations and long-lived keys
  are refused.
- **Signature.** The signature is over exactly these `SHA256SUMS` bytes, by the
  certificate's key, and the digest the bundle names matches.
- **Certificate.** A code-signing leaf (key usage and extended key usage, no
  unknown critical extension) issued by a Fulcio certificate authority of the
  trust root, and every certificate on the way valid at each proven signing
  time. The authority must have been in service then too.
- **Identity.** The certificate's only subject alternative name is
  `https://github.com/{repository}/{workflow}@refs/tags/{tag}`, its issuer is
  `https://token.actions.githubusercontent.com`, its source repository is
  `https://github.com/{repository}` and, when present, its source reference is
  `refs/tags/{tag}`. The tag must look like `v1.2.3`: branches and
  prereleases cannot be asked for.
- **Transparency log.** Every Rekor entry records this file's digest, this
  signature and this certificate, is from a log in the trust root, and carries
  the log's signed entry timestamp and/or an inclusion proof that leads to a
  checkpoint the log signed. Rekor v1 (`hashedrekord` 0.0.1) and Rekor v2
  (0.0.2) entries.
- **Time.** At least one signing time is proven: the integrated time vouched
  for by the signed entry timestamp, or an RFC 3161 timestamp over the
  signature signed by a timestamp authority of the trust root. A timestamp is
  read as a `TimeStampResp` whose status is granted (what Sigstore bundles
  carry) or as a bare token. Timestamps are checked whenever the root has a
  timestamp authority; a bad one fails the whole check. Each log's key must
  have been valid when its entry was signed, or, for an entry without a signed
  entry timestamp, at every proven signing time.
- **List.** `SHA256SUMS` is at most 64 KiB, each line exactly
  `<64 lowercase hex digits>  <file name>`, plain file names, no name twice.

Not checked: the certificate transparency (SCT) proofs embedded in Fulcio
certificates, and revocation (Sigstore's certificates live for ten minutes and
have none). Witness signatures on checkpoints are ignored.

## Command

```bash
cargo run -p nw-release-verify -- \
  --repository OWNER/NAME --tag v1.2.3 \
  [--workflow .github/workflows/release.yml] \
  SHA256SUMS SHA256SUMS.sigstore.json
```

It prints `OK: …` and exits 0, or prints the reason and exits 1. Then check the
downloaded files against the list, for example with
`sha256sum --ignore-missing -c SHA256SUMS`.

## Trust root

`trust/trusted_root.json` is a copy of Sigstore's public-good
`trusted_root.json`. Refresh it with `scripts/update_sigstore_trust_root.py`,
which fetches it through Sigstore's TUF repository and compares it with the
`sigstore/root-signing` repository's copy, then review the printed changes. The
test `the_embedded_root_is_current` fails once the pinned copy has no current
log key or certificate authority left, or a current authority's certificate
has expired.

## Tests

`tests/fixtures/` holds the `SHA256SUMS` and `SHA256SUMS.sigstore.json` of
published NeuroWatch Motion and NeuroWatch Detect releases (public release
files). `tests/real_releases.rs` verifies each of them and refuses every kind
of tampering; `tests/fake_pki.rs` builds bundles with a made-up certificate
authority, log and timestamp authority to reach every check, passing and
failing.
