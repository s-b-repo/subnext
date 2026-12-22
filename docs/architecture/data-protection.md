# Data protection

L0 is append-only by design: corrections supersede, nothing is overwritten,
and the transcript stays an audit log. The same property means a credential
pasted into a transcript is persisted into every derived state built from it.
This page covers the controls for what the runtime keeps and who may reach it.

> **Opt-in, except session access.** Redaction, the source ledger, the privacy
> audit and verified removal change nothing unless you ask for them. The
> default `dcr help` text and default `ingest` are unchanged;
> `dcr help-extended` lists the commands. Session access for `dcr serve` is
> not optional: `serve` needs an operator policy.

```bash
dcr privacy-audit [--strict] [--store PATH]
dcr ingest --redact [--allowed-use U] [--retention-days N] [--approved-by NAME] \
           [--session ID] --store PATH <path>...
dcr ledger --store PATH
dcr forget (--source ID)... | --session ID | --expired  [--out NEW_CONTAINER] --store PATH
dcr serve --session-policy PATH [--stop-file PATH] [--port N] [--sessions N]
```

## Redaction before storage

`ingest --redact` scans each file before it is stored and replaces each
finding with `[REDACTED:<label>]`. For a `password = …` style assignment only
the value is replaced, so an audit still shows which setting held a secret.
Ingest prints the per-label counts it redacted.

The detectors cover emails, phone numbers, payment cards, US social security
numbers, cloud and code-host access keys, chat tokens, API keys, JWTs, bearer
tokens, private-key blocks, credentials inside URLs and credential
assignments. They also find the same secrets after base64, hex or
percent-encoding, and keys split with separators or lowercased. The detector
set is versioned (`dcr-privacy-v1`), and the version is recorded with every
redaction.

What it does not cover: names and postal addresses, secrets in formats it has
no rule for, encodings other than the four above, and secrets shorter than the
detectors' length floors. It is a floor, not a proof.

## The source ledger

The ledger is `<store>.ledger.json`, next to the store. It holds one record
per stored source:

- source id and origin;
- session, if `--session ID` was given;
- allowed use (`--allowed-use`, `unspecified` when omitted);
- retention in days and the resulting expiry (`--retention-days`);
- approver (`--approved-by`);
- when it was recorded;
- whether redaction ran, under which detector version, and the counts per label;
- the SHA-256 of exactly what was stored;
- status, and for removed sources when and whether removal was verified.

Ingest writes the ledger only when one of `--redact`, `--allowed-use`,
`--retention-days`, `--approved-by` or `--session` is given, or a ledger
already exists. Without those, `ingest` behaves as before.

`dcr ledger` lists the records, stored sources without an active record, and
records past their retention.

## Privacy audit

`dcr privacy-audit` first checks the detectors against built-in synthetic
fixtures: per label, planted against detected, whether redaction left any
residue, and false positives on benign look-alikes such as IP addresses, git
hashes, UUIDs, timestamps, placeholders and prose about passwords. If the
store exists, it then reports findings in the stored text and, with a ledger,
the sources without an active record and the records past retention.

`--strict` turns any problem into a non-zero exit: an incomplete fixture
audit, a finding in the store, an unrecorded source or an expired record.

The fixtures are synthetic and obviously fake. The test files assemble the
secret-shaped ones from fragments at run time, so the source tree holds no
complete credential-shaped string for repository secret scanners to flag.

## Verified removal

`dcr forget` removes sources and then proves they are gone.

- `--source ID` matches a stored document id or its source path, and can be
  repeated. It works without a ledger.
- `--session ID` and `--expired` select through ledger records, so they only
  reach sources ingested with a ledger.

Removal rebuilds the runtime from the *remaining* L0 sources, so graph nodes,
supersession and contradiction edges, the lexical and vector indexes, the
evidence map and cached summaries are recomputed rather than patched. Skills
and committed facts whose provenance survives are carried over. Anything citing
a removed span is dropped. The learned semantic index is a derived sidecar and
is deleted; rebuild it with `dcr semantic-index`.

The result is reloaded from disk and checked: no removed document or span id,
no node citing a removed span, no node value only the removed material
contained, no evidence-map entry, no retrieval hit holding removed text, and
none of those ids or sentences anywhere in the persisted bytes. `forget` exits
with an error if that check fails. The ledger keeps the removal record (ids,
origin, digest, time, verdict), not the content.

A `.context` container is append-only and hash-chained, so objects cannot be
deleted from it without breaking every later checkpoint. For a container,
`forget` needs `--out NEW_CONTAINER`: it writes the remaining sources to the
new container and verifies that. The old container still holds the removed
objects in its history. Destroying it is left to the operator, once the new one
has been checked. See [context integrity](context-integrity.md).

Library callers that hold sessions in a `SessionRouter` can call
`SessionRouter::forget(session)`. It drops that session's runtime, ingest
accounting and LRU slot. It returns `false` and removes nothing while a request
holds the session. `dcr serve` does not expose it.

## Session access for `dcr serve`

`dcr serve` refuses to start without `--session-policy PATH`. The policy file
is owned by the operator:

- it must be a regular file, not a symlink, with mode `0600` or stricter, and at
  most 64 KiB;
- each non-empty line that is not a `#` comment is one row:
  `subject workspace read|write expires_unix sha256`;
- `sha256` is the hex SHA-256 digest of the client's credential, which is 64
  hexadecimal characters; the file never holds the credential itself;
- subject and workspace labels are 1 to 64 characters of letters, digits, `-`
  and `_`, and a digest may appear only once.

The service binds to loopback only. A client sends `AUTH <credential>` first,
then `ASK <workspace>/<session> <query>` or
`INGEST <workspace>/<session> <length>` followed by that many bytes. A
credential reaches only its own workspace. `read` allows `ASK`; `write` also
allows `INGEST`. The policy is re-read at every authentication, so editing the
file revokes access from an open connection, and an expired row stops working
at its expiry time. Each connection has a 10-second read and write timeout and
at most 128 commands, an ingest body is capped at 16 MiB, and about 32
connections are served at once.

The stop file defaults to `stop` next to the policy file (`--stop-file PATH`
overrides it). While it exists, `serve` will not start, an open service stops
accepting connections, and authentication fails.
