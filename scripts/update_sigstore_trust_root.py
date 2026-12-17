#!/usr/bin/env python3
"""Refresh the Sigstore trust root pinned in crates/nw-release-verify.

The crate verifies release signatures offline against the keys in
``crates/nw-release-verify/trust/trusted_root.json``: the Fulcio certificate
authorities, the Rekor transparency log keys and the timestamp authorities of
Sigstore's public-good instance. Sigstore rotates them from time to time; the
crate's ``the_embedded_root_is_current`` test fails when the pinned copy has
no current key left.

By default this fetches ``trusted_root.json`` through Sigstore's TUF
repository (timestamp -> snapshot -> targets -> the target named by its
SHA-256) and checks it against the copy in the sigstore/root-signing GitHub
repository: two independent channels must agree. It does not verify the TUF
signatures themselves; review the printed changes before committing.

    scripts/update_sigstore_trust_root.py            # fetch, compare, write
    scripts/update_sigstore_trust_root.py --check    # report only
    scripts/update_sigstore_trust_root.py --from FILE

Standard library only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import urllib.request
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

TUF_CDN = "https://tuf-repo-cdn.sigstore.dev"
GITHUB_COPY = (
    "https://raw.githubusercontent.com/sigstore/root-signing/main/targets/trusted_root.json"
)
TARGET = "trusted_root.json"
PINNED = Path(__file__).resolve().parent.parent / (
    "crates/nw-release-verify/trust/trusted_root.json"
)
MEDIA_TYPES = {
    "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
    "application/vnd.dev.sigstore.trustedroot+json;version=0.2",
    "application/vnd.dev.sigstore.trustedroot.v0.2+json",
}
LIMIT = 1024 * 1024


def fetch(url: str) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "trust-root-refresh"})
    with urllib.request.urlopen(request, timeout=30) as response:
        data: bytes = response.read(LIMIT + 1)
    if len(data) > LIMIT:
        raise SystemExit(f"{url}: larger than {LIMIT} bytes")
    return data


def fetch_json(url: str) -> dict[str, Any]:
    value = json.loads(fetch(url))
    if not isinstance(value, dict):
        raise SystemExit(f"{url}: not a JSON object")
    return value


def version_of(value: object, what: str) -> int:
    """A TUF metadata version: a positive integer (it goes into a URL)."""
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise SystemExit(f"the {what} version {value!r} is not a positive integer")
    return value


def from_tuf() -> bytes:
    """The trust root named by the TUF repository's current targets."""
    timestamp = fetch_json(f"{TUF_CDN}/timestamp.json")
    snapshot_meta = timestamp["signed"]["meta"]["snapshot.json"]
    snapshot_version = version_of(snapshot_meta["version"], "snapshot")
    snapshot = fetch_json(f"{TUF_CDN}/{snapshot_version}.snapshot.json")
    targets_meta = snapshot["signed"]["meta"]["targets.json"]
    targets_version = version_of(targets_meta["version"], "targets")
    targets = fetch_json(f"{TUF_CDN}/{targets_version}.targets.json")
    target = targets["signed"]["targets"][TARGET]
    digest = target["hashes"]["sha256"]
    if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise SystemExit(f"the target's SHA-256 {digest!r} is not 64 lowercase hex digits")
    data = fetch(f"{TUF_CDN}/targets/{digest}.{TARGET}")
    if len(data) != target["length"] or hashlib.sha256(data).hexdigest() != digest:
        raise SystemExit("the TUF target does not match its length or SHA-256")
    return data


def validate(data: bytes) -> dict[str, Any]:
    root = json.loads(data)
    if not isinstance(root, dict):
        raise SystemExit("the trust root is not a JSON object")
    if root.get("mediaType") not in MEDIA_TYPES:
        raise SystemExit(f"unexpected media type {root.get('mediaType')!r}")
    for field in ("certificateAuthorities", "tlogs"):
        if not root.get(field):
            raise SystemExit(f"the trust root has no {field}")
    return dict(root)


def entries(root: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Each key or authority, by a stable name, with its validity."""
    out: dict[str, dict[str, Any]] = {}
    for kind in ("tlogs", "ctlogs"):
        for log in root.get(kind, []):
            name = f"{kind} {log.get('baseUrl', '?')} {log['logId']['keyId']}"
            out[name] = log["publicKey"].get("validFor", {})
    for kind in ("certificateAuthorities", "timestampAuthorities"):
        for authority in root.get(kind, []):
            chain = authority.get("certChain", {}).get("certificates", [])
            first = chain[0]["rawBytes"] if chain else ""
            fingerprint = hashlib.sha256(first.encode()).hexdigest()[:16]
            name = f"{kind} {authority.get('uri', '?')} {fingerprint}"
            out[name] = authority.get("validFor", {})
    return out


def is_current(valid_for: dict[str, Any], now: datetime) -> bool:
    end = valid_for.get("end")
    if end is None:
        return True
    return datetime.fromisoformat(end.replace("Z", "+00:00")) > now


def report(new: dict[str, Any], old: dict[str, Any] | None) -> None:
    now = datetime.now(UTC)
    new_entries = entries(new)
    old_entries = entries(old) if old is not None else {}
    for name, valid_for in sorted(new_entries.items()):
        if name not in old_entries:
            mark = "added  "
        elif old_entries[name] != valid_for:
            mark = "changed"
        else:
            mark = "same   "
        state = "current" if is_current(valid_for, now) else "ended"
        start = valid_for.get("start", "-")
        end = valid_for.get("end", "-")
        print(f"{mark} {state:7} {start} .. {end}  {name}")
    for name in sorted(set(old_entries) - set(new_entries)):
        print(f"removed                {name}")


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    parser.add_argument("--from", dest="source", type=Path, help="use this trusted_root.json")
    parser.add_argument("--check", action="store_true", help="report only, write nothing")
    args = parser.parse_args()

    if args.source is not None:
        data = args.source.read_bytes()
    else:
        data = from_tuf()
        github = fetch(GITHUB_COPY)
        if json.loads(github) != json.loads(data):
            raise SystemExit("the TUF repository and the GitHub copy disagree; stopping")
    new = validate(data)
    old = json.loads(PINNED.read_bytes()) if PINNED.exists() else None
    report(new, old)

    if old == new:
        print("The pinned trust root is up to date.")
        return 0
    if args.check:
        print("The pinned trust root differs; run without --check to update it.")
        return 1
    PINNED.parent.mkdir(parents=True, exist_ok=True)
    PINNED.write_bytes(data)
    print(f"Wrote {PINNED.relative_to(PINNED.parents[3])}; review the changes above, then")
    print("run: cargo test -p nw-release-verify")
    return 0


if __name__ == "__main__":
    sys.exit(main())
