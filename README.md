# BranchMortar

BranchMortar is a local version store for editing a sealed dataset while the main branch continues accepting writes. Branches share their ancestor versions, so sealing and forking write catalog events without copying key values. The daemon accepts independent clients over a Unix-domain socket. Use a dedicated data directory on a Linux filesystem with working file locks, atomic rename and fsync.

## Build and run

```sh
cargo build --offline --locked --release
mkdir -p var
target/release/branchmortar serve --data var/db --socket var/branchmortar.sock
```

In another terminal, use the client's `session` mode to keep one connection across commands. `ctl` opens a new connection for one operation.

```sh
target/release/branchmortar session var/branchmortar.sock <<'EOF'
PUT main 646f63 62617365
SEAL main original
FORK original draft
PUT draft 646f63 6669656c64
PUT main 6e6577 6d61696e
FREEZE draft
PREPARE review draft main source
PLAN review - 16
PUBLISH review
GET branch:main 646f63
GET snapshot:original 646f63
FLUSH
CHECK
BYE
EOF
```

The example merges the draft's change to `doc`. Main keeps its other new key, and the original snapshot still returns the old revision of `doc`. Rerun `PUBLISH review` after restarting with the same data directory to retrieve the original receipt. `HELP` lists protocol commands.

## Keys, versions and views

Keys are nonempty byte strings up to 256 bytes. Values can be empty and hold at most 16,384 bytes. Use hexadecimal on the socket and `~` for an empty value. Names and merge request IDs use 1–64 ASCII letters, digits, dashes or underscores. The socket protocol uses one ASCII command per line. Every reply has an `OK` or `ERR` header, tab-separated fields, optional data rows and a line containing `END`.

Every committed data change belongs to `(branch ID, key, revision)`. A batch staged with `BEGIN`, `SET` and `UNSET` commits up to 256 distinct keys at one revision. The transaction holds the branch's identity from `BEGIN`, and advances a writable branch even if that branch received other commits in the meantime. Use `DISCARD` to release an uncommitted batch. Held views and staged writes belong to their connection.

A view looks at its own branch up to a fixed revision and then walks its immutable ancestor layers. The first stored version wins. `GET` distinguishes `missing`, a `deleted` tombstone and a `value` with its physical origin. Writing the empty value creates a live key. `TRACE` reports the version visible in each ancestor layer and marks the winning layer. `SCAN` walks ordered keys over a half-open interval with an exclusive continuation key, using `-` for an omitted bound or cursor. `DIFF` compares two views by either content or exact revision. Use named snapshots or one connection with `HOLD` for stable pagination while writers continue.

`FREEZE` makes a branch read-only and leaves its parent writable. `DROP-SNAPSHOT` releases a name. `DROP-BRANCH` releases a branch name, while descendants and independent snapshots keep their own views. Reusing a name creates a distinct branch ID. The main branch is always ID zero.

## Reviewing and publishing a merge

A branch merges into the parent identity from which it forked. `PREPARE request source target policy` captures the source head, target head and common base. It compares all effective source edits against that base. The plan stores those three states and the original version of each reported key. An identical value on both sides is equivalent, even when each branch wrote it separately. A change made on only one side wins without conflict. Distinct edits on both sides conflict, including update versus deletion. The policy `reject` leaves a conflicting plan unable to publish. `source` and `target` resolve conflict keys in favor of one side. The policy `review` opens an item-by-item adjudication queue: every conflict key must receive an explicit verdict before the plan can publish.

`DECIDE request key choice [value]` records the verdict for one conflict key in the same plan. Keys use hexadecimal on the socket. The choice is one of:

- `target` — keep the captured mainline (target) cell; the key is not part of the publish batch, so its existing version and stamp are untouched.
- `source` — adopt the captured branch (source) cell, including a source deletion tombstone.
- `custom` — write a brand-new value supplied as hexadecimal, or `~` for an explicit empty (live) value. The fourth field carries the value; the bare form `DECIDE request key HEX` is shorthand for a custom verdict.

Choices are case- and separator-tolerant: `main`/`mainline`/`ours`/`keep` alias `target`, `branch`/`theirs`/`take`/`adopt` alias `source`, and `new`/`value`/`fill`/`override` alias `custom`; the command names `RESOLVE`, `ADJUDICATE`, `CHOOSE`, `VERDICT` and `JUDGE` are accepted as aliases for `DECIDE`. Re-issuing a verdict for the same key replaces the previous choice while the plan is prepared. Each verdict is appended to the WAL as a checksummed `decide` record and synchronized before acknowledgement, so restarting the daemon and running `PLAN request` shows every confirmed choice and the review can continue without redoing them. `PLAN` edit rows append the current choice (`-`, `target`, `source` or `custom`); every decided key additionally emits a `verdict` data row with the key, choice and the custom value hex (`-` for target/source), keeping large custom payloads out of the fixed-width edit row. The `PLAN` header and `PLANS` merge rows carry the number of decided and still-pending conflicts.

While any conflict lacks a verdict under `review` (or a `reject` plan has not been adjudicated), `PUBLISH request` returns `conflict` and the target branch receives no merge writes at all — automatic source-only and equivalent entries are held in the same plan and are only applied by the single publish batch. A recorded verdict also overrides the global `source`/`target` policy for that one key, and adjudicating every conflict turns a `reject` plan into a publishable one.

`PUBLISH request` applies the captured source edits and the adjudicated choices as one atomic batch using the chosen policy. If the target advances after preparation, publication returns `stale`; the request and all of its verdicts stay in the catalog and remain fully viewable with `PLAN`/`PLANS` (and can be retired with `ABORT`), while the operator prepares a new request for the moved target. Later source writes do not change the prepared edits or the verdicts. The WAL record binds the selected writes and their terminal receipt. Empty and target-only merges still receive a terminal receipt, and a target with zero merged writes keeps its previous head. Retrying publication returns that same receipt even after a restart or newer writes. Review orphaned requests using `PLAN` or `PLANS`, and retire a prepared request with `ABORT`. Merge previews hold at most 512 changed keys and 20 MiB of key and value payload; custom verdict payloads are bounded by the same 16 KiB per-value limit and the retained review budget.

A review session looks like this:

```sh
target/release/branchmortar session var/branchmortar.sock <<'EOF'
PREPARE review draft main review
PLAN review - 16
DECIDE review 6b656570 target
DECIDE review 74616b65 source
DECIDE review 637573746f6d custom 6e65772d76616c7565
PLAN review - 16
PUBLISH review
EOF
```

The first `PLAN` lists each conflict with its three captured cells and pending choice columns; after the three `DECIDE` lines the header reports `decided=3 pending=0` and `PUBLISH` applies exactly the derived batch.

## Files, maintenance and audit

`journal.wal` carries checksummed, consecutively numbered records. Each mutation is synchronized before the daemon acknowledges it. Flush writes a L0 sorted table and publishes its descriptor in `MANIFEST`. Compaction reconciles reachable key versions, including ancestors, snapshots and held views, and writes one L1 table. Immutable sorted tables are checksummed and their filenames carry the level and catalog generation. A manifest edit is published after the table is durable. `CLEAN` removes inactive recognized table names. The WAL stays available for reconstructing branch metadata and auditing source versions.

On open the daemon takes an exclusive filesystem lock, validates active files against the manifest, and replays later writes plus catalog events. An incomplete final frame is trimmed once the surviving prefix covers the manifest checkpoint. A complete frame with a bad checksum, an out-of-order revision, or a conflicting table row fails the open. `ARTIFACTS` reports actual file lengths and active status. `CHECK` reads active tables and the current manifest from disk. `WAL` lists real frame offsets and sizes. `AUDIT SUBJECT START END` independently derives the latest local versions at each captured layer from the WAL and compares them with the loaded index. For a large view, narrow the interval to stay within the audit budget.

Export a named snapshot as a read-only archive if it needs to outlive the database directory. Export pages through one held view, records branch and revision stamps, verifies row ordering and publishes the completed file to a new destination.

```sh
target/release/branchmortar export var/branchmortar.sock original var/original.bma
target/release/branchmortar archive-check var/original.bma
```

The portable archive includes the view chain, visible rows, tombstones and an integrity trailer. The offline checker validates frame bounds, version origins, ordering, counts and checksums. Integrity checks identify accidental corruption. Archive publication uses a same-directory staging file.

BranchMortar serializes WAL publication and table maintenance under a writer lock. Use bounded batch and page sizes on a memory-limited service. A table is limited to 128 MiB and 524,288 rows, and the active manifest holds up to 1,024 table descriptors. The default server allows 32 connected clients with 60-second socket timeouts. The local socket grants its owner access to all branch and maintenance commands.

## Verification

```sh
cargo test --offline --locked --all-targets
cargo build --offline --locked --release --bin branchmortar
python3 -B scripts/smoke.py --binary target/release/branchmortar
python3 -B scripts/review_check.py --binary target/release/branchmortar
```

The smoke program launches one daemon and two editing connections, keeps a stable reader, flushes two tables, exercises a conflict, compacts and restarts the daemon. The review checker drives the per-key adjudication workflow over the socket: three conflict verdicts in one plan, command/choice aliases, the unresolved-publish gate, decision persistence across an unclean restart, stale-target rejection with retained verdicts, source writes during review, and a `decide-synced:exit` fault recovery.

The built-in fault control is available for a disposable store. For example, `--fault publish-synced:exit` causes a deliberate process exit after the terminal frame is synchronized and before the publishing client receives its response; `--fault decide-synced:exit` does the same after a verdict frame is synchronized. `POINT:pause` emits a boundary marker and waits for a supervisor to stop the test process.
