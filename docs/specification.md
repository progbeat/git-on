# git-on behavioral and performance specification

This document defines required behavior. The implementation status below is
separate from that contract; a requirement is not a claim of a passing test.

## Command and revision

- `git on [REPOSITORY] REV [OPTIONS] -- COMMAND [ARGS...]` selects a local
  revision, or a source and revision when REPOSITORY is supplied.
  Resolve the selected Git tree once and launch the given argv from
  its root without introducing a shell.
- The selected tree, not the index or working directory, determines source
  contents throughout the run. Later changes to refs do not change that tree.
- The command remains an ordinary program: standard streams, filesystem errors,
  and inherited environment retain their documented meanings. stdin, stdout,
  and stderr are inherited directly; git-on does not capture or tee output.
- Only `GIT_ON_TREE_OID` is added or overridden in the child environment. No run
  ID, output-directory, or run-directory variable is synthesized or consumed.
  Caller-provided variables with such names remain ordinarily inherited.
- Every child-command invocation requires a `--` separator. The first `--`
  always ends runner argument parsing; it cannot escape a revision. Before it,
  accept one operand for the local revision or two for repository and
  revision. Recognized `--verify`, `--backend=auto|fuse|nfs|copy` and
  `--write-policy=none|ignored|untracked|all` options may appear anywhere before
  the separator, interspersed with those operands. Boolean options may
  repeat and combine idempotently. Parse only git-on's recognized options;
  every other token is a Git operand, including an empty or option-looking
  token. Preserve its original bytes without splitting or normalization.
- Everything after the first separator is literal command argv, including a
  command name beginning with `-`, unknown options, `--keep`, `-k`, and further
  `--` tokens. Empty later arguments and non-UTF-8 bytes are preserved. No shell
  or string re-tokenization is introduced.
- A missing separator, missing revision operand, more than two positional operands,
  malformed git-on option, or missing/empty command name returns usage status 2
  with a clear diagnostic before Git resolution or runtime-state creation.
  First-token `--help`/`-h`, `--version` and `--cleanup` retain their separate
  existing handling and do not require a child-command separator. These
  spellings after the separator are ordinary command argv.
- Migration from 0.1.x requires inserting the separator before every command:
  `git on REV command args` becomes `git on REV -- command args`.
  `--keep` and `-k` before the separator are removed options and return usage 2.
  Save required logs and artifacts to explicit external paths.
- git-on has no built-in execution logs, durable run manifests, artifact export,
  or experiment-recording layer. Callers may record output externally.

## Source selection and observable state

With one operand, native Git resolves the revision through
`git rev-parse --verify --end-of-options`. Git interprets abbreviations,
ancestry, reflogs and `HEAD:path`. With two operands, use native Git to resolve
remote names and apply URL rewrites once, then classify the source by syntax.
HTTPS URLs, SSH URLs and SCP-style addresses select network sources even if
the same spelling names a local directory. With an explicit local source,
including `file://` or a remote name that resolves to a local path, resolve the revision
and read its objects as in `git -C PATH on REV`. A named remote uses the
effective `remote.<name>.url` setting. Object directories and
alternates follow native Git's repository setup, including bare repositories,
linked worktrees and byte-valued paths. Do not interpret a local revision as
a fetch destination.

The supported network profile is direct HTTPS with HTTP/2 or direct OpenSSH,
both using Git protocol v2. Use it for all network fetches, including retries
and backend fallbacks. Git-on invokes no system `git fetch`. Select `HEAD`, an
exact ref, an unambiguous short branch or a full SHA-1 OID, then use the fixed
OID throughout the invocation. The selected object must yield a tree. See
[the remote guide](remote.md) for supported configuration and authentication.

Git-on may read repositories and receive remote objects. Outside its private
runtime space and the visible snapshot, its own operations must leave
repository refs, indexes, objects, configuration, worktree files, other user
files and configuration, persistent credential state, and remote state
unchanged. This applies to helper processes and to setup, cancellation,
failure, completion and stale-run cleanup. Git-on creates no permanent clones
and executes no reference-update or fsmonitor hooks for source selection.
The command after `--` follows the snapshot's write policy independently.

With `--verify`, use `git verify-commit` for a commit OID or `git verify-tag`
for an annotated tag OID, with the effective Git configuration and the
configured verifier's normal profile. The ordinary effects of native
`git verify-commit`, `git verify-tag`, and the configured verifier are
outside Git-on's state guarantee. Native verification and its configured
helper inherit the caller's `TMPDIR`. Git-on chooses scratch for the private
repository used to present the exact remote object. The target of a verified tag
comes from that exact tag object. A moved ref cannot change the selected
snapshot. A rejected signature or unavailable selected object prevents the
child from starting. OpenSSH may run explicitly configured `Match exec`
commands as it evaluates connection settings. Effects of those commands are
outside Git-on's guarantee as well.

## Internal storage and buffers

Keep loaded tree metadata and other service data in RAM. Git-on and its
helpers limit internal disk writes to verified objects evicted from the LRU,
filesystem entries needed to identify and recover private runs, and helper files
when the ordinary-directory fallback is used. Git-on prefers a writable,
already mounted in-memory filesystem for native Git work directories and the
SSH ownership record. It uses the private run directory and its usual
cleanup when a memory filesystem is unavailable.
The visible `--backend=copy` tree and private backing for user writes may use
ordinary filesystem storage.

Pass immutable data already in RAM by reference or by transferring ownership
of its buffer. Where the benefit justifies the complexity, compute and cache
needed results during processing, taking into account the libraries in use.

## Filesystem policy

Remote demand, run-local object lifetime, native verification, authentication
limits and acceptance requirements are normative in [the remote guide](remote.md).
The native mount and write-policy contracts apply to local and remote runs.

- `--write-policy=ignored` is the default and preserves the existing contract.
  Entries present in the selected tree are immutable. An ignore match does not
  permit changing, replacing, removing, renaming, or shadowing tracked entries.
- In `ignored`, new paths are writable only when ignored by applicable `.gitignore` files in
  the selected tree, using Git's nested, negated, anchored, and ignored-parent
  semantics. Host-global rules, `.git/info/exclude`, working-tree edits, and new
  runtime `.gitignore` files do not alter this policy.
- `--write-policy=none` makes the entire mount read-only, including ignored paths,
  contents, namespace operations, links, and metadata changes.
- `--write-policy=untracked` allows creating and mutating paths absent from the
  selected Git tree without consulting ignore rules. The index and working copy
  do not define tracking. Selected-tree entries remain immutable, including
  their parent directories: rename, deletion and replacement cannot bypass
  tracked-file protection. New paths inside a tracked directory are permitted.
- `--write-policy=all` permits ordinary file creation, modification, deletion,
  rename, links and supported metadata changes within the mount, independent of
  ignore rules. Source payloads are copied only when required for mutation;
  directory renames keep demand-loaded source origins. Git objects, the index,
  and the working copy stay unchanged. Unsupported filesystem operations retain
  their existing error contracts.
  Source bytes loaded for copy-up receive Git OID verification on first
  preparation. Copy-up uses ordinary I/O for prepared source bytes and skips
  repeat OID verification and spill block checks. Commit private backing at
  the first successful content change, including a short write that changes
  a prefix. Until then, reads use the immutable source with verification.
  Once private backing is committed, the source integrity guarantee ends for
  the entire file, including ranges retained from the source. All ranges use
  ordinary I/O with normal passthrough eligibility.
- The same rule governs all programs and languages. No Python, uv, Numba, cache,
  or environment-directory exception exists.
- A disallowed filesystem operation returns an appropriate ordinary filesystem
  error to the caller. Denial alone does not make git-on kill the application.
  The application may handle the error, continue, or exit normally.
- The writable layer is fresh for each run. Git-on creates a private directory,
  normally in the system temporary location's `git-on` group or in a group
  for the current user. Git-on establishes ownership before publishing a group.
  If neither group is available, the run uses a private directory
  directly under the system temporary location. The temporary filesystem's
  capacity and operating-system limits apply.
- Completion unmounts the snapshot when mounted and deletes the private run.
  The last run removes its empty group when Git-on owns it.
  `--keep` and `-k` are removed before the separator; child argv remains literal.
  Host paths explicitly written by the command are outside this cleanup scope.
- Leave inherited file-size limits (`RLIMIT_FSIZE`) and `SIGXFSZ` handling
  to the host. Handle recoverable resource errors through ordinary operation or
  runner failures and orderly cleanup whenever possible. Manual stale-run recovery
  does not justify abrupt termination for an error that can be handled.
- Abrupt process or machine termination and busy mounts may require stale-run
  cleanup. Recovery verifies the mount identity and identifies any owned SSH
  socket. The private run lock identifies the run. The ownership record
  identifies the SSH master across process termination.
  Recovery refuses active directories, avoids unrelated mounts, and leaves
  the source repository and refs named in earlier recovery records unchanged.
- The filesystem is not a host security sandbox. This contract does not promise
  isolation from external files, processes, networks, or inherited credentials.

## Backend selection and materialization

[Startup indication](startup-indication.md) defines progress display, terminal
ownership, and clearing before command execution.

`--backend=auto` is the default. On Linux it selects FUSE when available.
Missing kernel passthrough is only an optimization limitation and retains
ordinary FUSE I/O. Before launching the child, discovery identifies absent or
inaccessible `/dev/fuse` or `fusermount3`. macOS 26 and later use the built-in
client with the [private NFSv4.1 server](nfs.md). The macOS CLI runs on macOS 13
or later.

An explicit `--backend=fuse` or `--backend=nfs` requires that mount.
`--backend=copy` requires explicit `--write-policy=all` and creates an eager
temporary copy of the pinned tree. Auto permits the same copy with explicit
`--write-policy=all` when a native backend is unavailable. A macOS mount
attempt may fall back after checked cleanup of the partial mount and before
launching the command. Git resolution, verification, object loading and child
execution errors must propagate. Never rerun a command after a mount or
runtime failure. See the
[platform requirements](platforms.md).

The copy backend reads the same pinned tree eagerly, preserves bytes,
symlinks and executable modes, and never applies checkout filters or fabricates
`.git`. Unsupported objects/names, case or normalization collisions and host
symlink/permission limitations fail before launch, rather than overwriting,
renaming or omitting entries. This can fail on an entry the child would not use.
It costs full-tree startup time, network transfers and temporary disk space.
Host filesystem operations, xattrs and locks follow the host's ordinary behavior;
this backend implements the explicit-all subset.
The lazy startup and performance requirements below apply to both native mounts.

Remote materialization obtains the selected revision in one shallow transfer.
A mount fallback reuses the original selection and fetches the full snapshot
in one additional shallow transfer. Decode incoming pack data in memory and
materialize verified objects into their final paths. Reuse already prepared
contents for repeated OIDs.

## FUSE operation coverage requirement

Every callback in the locked `fuser::Filesystem` trait must have an explicit,
reviewed entry in the [FUSE acceptance matrix](fuse-coverage.md). The inventory
must distinguish application overrides, inherited lifecycle defaults, inherited
unsupported handlers, and operations excluded by the supported Linux platform.
A dependency update or newly added callback must fail the completeness guard
until its contract and evidence are reviewed.

For every Linux callback, tests must exercise actual fuser dispatch into the
real filesystem or inherited handler and assert its reply/state contract.
Supported operations require positive behavior and meaningful negative or
boundary cases where applicable. Rejections must check that protected bytes and
namespace state remain unchanged. Mount-bypassed operations, credentials and
invalid handles may be tested using the protocol harness; such tests must never
be reported as real mounts.

Real-FUSE acceptance must additionally verify supported syscall behavior and
intentional kernel fallbacks, including creation, synchronization, statistics,
rename flags, directory pagination and unsupported optional operations.
`DefaultPermissions`, unnegotiated capabilities and kernel caching must be
documented when they bypass callbacks. In particular, syscall success does not
prove that an unsupported callback is implemented, and ordinary file creation
does not substitute for testing `mknod`.

The matrix must map operations to existing named tests, distinguish default
`ENOSYS` replies from Linux's observable fallback/errors, and record platform
exclusions and limits. CI must check inventory/reference completeness and run
both protocol tests and non-skipped real-FUSE tests on the exact revision under
review. A passing inventory guard is not execution evidence; passing scenarios
are not an assertion of exhaustive inputs, all host failures, or 100% branch
coverage. Material discovered coverage gaps become regression cases before the
affected behavior is claimed verified.

## Lazy access and performance

The objective is minimal launch overhead and demand-driven work, including for
repositories with millions of paths. Native mounts must avoid full checkouts
and complete in-memory copies of the selected tree.

1. Before launching the child, git-on must not recursively enumerate the entire
   selected tree, load every blob, or materialize all source files. Selecting
   the root tree OID and establishing the mount are permitted startup work.
   Report a read error if an unfetched local object becomes unavailable, for
   example after Git garbage collection. Unvisited subtrees must not be
   traversed merely to start the command.
2. Lookup, attributes, directory listing, and reads load metadata or contents
   needed for those operations. Listing a directory may decode that directory's
   tree object, but must not recursively enumerate its children. Resolving a
   deep path may read its ancestor trees.
3. File contents are loaded on demand. Directory listings alone do not load
   file payloads. On reusable remote transports, the first actual request for
   a regular-file OID in an opened directory can schedule subsequent OIDs in
   depth-first order through already opened directories. The window starts at
   four objects. When first accesses confirm earlier forecasts, the planner
   can group remaining files from the current and recently opened directories.
   A lookup in an
   unopened directory may load only the necessary blob headers, applicable
   ignore files, and required Git object decoding.
4. Git storage encoding may require decoding a whole object or its delta bases,
   even for a partial read. Remote read-ahead uses the already parsed directory
   view and does not open additional trees. Measurements distinguish requested
   objects, speculative transfers, and necessary storage-level decoding.
5. Write-policy checks must load applicable pinned ignore rules on demand and
   check relevant tracked paths without a whole-tree scan. Protecting a tracked
   ancestor does not require enumerating all its descendants.
6. Repeated operations should reuse useful decoded data instead of repeatedly
   decoding the same objects. Decoded memory caching must have an explicit bounded retention
   policy; walking many files must not retain every payload indefinitely.
   Active reads and unavoidable object decoding are accounted for separately.
7. Do not keep duplicate full source payloads merely to transfer data between
   snapshot and filesystem layers. Memory use should reflect demanded objects,
   active operations, and bounded caches, not the whole repository's contents.
   A writable source inode must not retain an additional complete immutable
   decoded backing merely for reuse. The last original inode transfers its
   backing; other original same-OID inodes, including unopened paths and
   open-unlinked references, retain their prepared bytes without repeated
   decoding. Ownership accounting may inspect selected-tree metadata when the
   first destructive source operation requires it; it must not preload blobs
   or become a launch, read or policy-check prerequisite.
8. Failures discovered in objects reached on demand must be reported through
   the corresponding operation or documented runner failure. Whole-repository
   validation must not be introduced as an implicit startup prerequisite.

The explicit [interview acceptance contract](interview.md#interview) is mandatory:

T_git_on <= T_materialize_same_revision + T_same_command_direct + O(N).

Compare one complete invocation with git clone/git checkout materializing the
same complete selected revision and then the identical direct-disk command.
Declare the same host/filesystem, source/transport, initial object and OS-cache
conditions; separate cold and warm cases. Account for cleanup explicitly on both
sides, without excluding Git-on's unmount or cleanup from T_git_on. Setup, every
process, fetch, decode, verification, metadata operation, traversal, internal
read/copy/write and cleanup are included in the total cost.

N is command-facing transferred read/write payload bytes plus metadata API
result bytes, including stat. Use the documented native API/ABI result layout
for that platform (for example, the public stat structure for a native stat API),
or a declared fixed equivalent for a higher-level API. Fix the representation
before measurement and use it consistently on both sides. Do not count language
heap allocation, internal wire/storage/index bytes or repeated passes as N.
Do not add artificial padding or count the same interface bytes twice.
Failed metadata calls contribute their public result/status representation, not
an unreturned stat payload. Zero-byte operations do not justify excluding their
execution cost or inventing internal bytes; N=0 cases still use the complete
materialize-plus-command comparison.

One-time required fetch, decode and verification may happen lazily within the
materialization budget. Prepared immutable source files remain reusable
within the same invocation, including close/reopen and decoded-cache eviction.
Extra delta bases received for Git pack decoding use a bounded compressed
cache before their first demand. Invocation-local temporary storage supports
reuse of prepared files. Count all work,
including native Git children, rather than proving this contract from loader-only
counters. Amortized/expected Big-O does not justify a large constant: minimizing
measured real overhead also remains required.

No numerical latency, throughput, or memory SLA has been agreed. “Fast” does
not establish a particular number of milliseconds. Measurements must report
hardware, software, storage, cache state, fixture shape, and the tested revision.

## Acceptance evidence

The following checks establish the lazy contract independently of ordinary
functional correctness:

- Build exactly one million leaf files for six-digit strings `000000` through
  `999999`. The first five digits are nested directories and the sixth is the
  filename: `123456` maps to `1/2/3/4/5/6`. Each directory has ten entries.
- Each leaf contains its six-digit number (with a documented optional newline).
  The benchmark harness chooses a seeded random number before timing, then runs
  `git on <tree-OID> -- cat <digit-path>`. Record the seed and chosen number and
  verify externally that stdout matches that number. No Python child script or
  its interpreter startup is required in the measured workload.
- Measure from git-on invocation until that correct stdout is observed, as well
  as child-start latency, total time, and peak memory where available. Fixture
  construction is excluded. Repeat trials and identify OS page-cache conditions
  where controlled. Remote invocations use independent temporary object stores;
  distinguish a fresh invocation from repeated access within the same run.
- Smaller fixtures can diagnose scaling, but do not replace the specified
  million-file case. Keep file contents and object reuse explicit in results.
- Observe Git object accesses where instrumentation is available. A no-op
  command must not cause a recursive tree walk; a one-file read must not load
  unrelated subtree contents. The opt-in `test-metrics` build may write counters
  to an explicit inherited `GIT_ON_TEST_METRICS_FD` pipe supplied by the test
  harness. Normal builds have no metrics channel, and instrumentation must not
  capture or replace the command's standard streams. Without such
  instrumentation, timings alone are not proof of lazy object access.
- Exercise lookup, `stat`, directory listing, one-file reads, repeated reads,
  and large-file partial reads separately. Record decoding dependencies and
  bytes where observable rather than inferring them from wall time.
- Visit more content than decoded memory-cache budgets and verify eviction
  without re-fetching objects already available in the run; do
  not count unavoidable kernel page cache as a second application-owned payload.
- Run the existing immutable-source, ignore-policy, lifecycle, and native-mount
  integration checks after changing the loading architecture. Performance must
  not weaken these semantics.

A benchmark fixture that reuses Git objects must disclose this: it measures
logical namespace growth but does not by itself model a million distinct blobs.
The [pre-merge CI coverage map](ci-performance.md) distinguishes complete
small/medium reads, a million-path namespace traversal with sampled payloads,
and the unchanged million-distinct-file lazy requirement above. Stress fixture
counts are test parameters, not product limits; smaller full reads must never
be reported as full million-file reads.

## Review regressions and bounded randomized stress

Every behavior defect found during review must gain a focused regression test
that reproduces the defect before its fix and passes afterward. Preserve the
trigger and assert the corrected observable result, including failed-operation
postconditions. Test and documentation defects need an appropriate guard or
targeted check too. For nondeterministic races, retain the observed failure and
explain the controlled regression strategy; never
invent a deterministic red result or claim exhaustive interleaving coverage.

A seeded randomized real-FUSE test must exercise bounded sequences of file and
directory operations against a model or differential oracle. Compare operation
results, applicable errors, contents, namespace and relevant metadata, including
immutable-source and pinned-ignore protection, after each step. On failure,
report the seed and executed operation trace for replay. Explicit limits on
operation count, generated entries, file sizes and elapsed test time keep CI
safe; these are test-harness limits, not quotas imposed on user commands.
Random stress supplements targeted regressions and the callback matrix; it does
not replace them or establish proof for all possible sequences.

## Implementation and verification

The implementation uses a shared pinned object store, demand-only metadata/blob
access, content caches and deferred inode creation. A byte-budgeted LRU holds
small blobs and reused disk blocks. A separate LRU retains the eight most
recently used complete large blobs, with capacity measured in objects. A
first read from a local or remote repository can load a whole large blob for
a range. After eviction, disk reads verify just the blocks they touch.
Network copy uses a 128 MiB payload LRU for complete blobs before
materialization. Readers of the same OID share verified buffers. Trusted
descriptors, digests of spilled blocks and parsed directories remain in RAM for
touched unique objects outside that payload budget. Raw tree
bytes and disk object/name indexes are not retained. The FUSE layer retains no
duplicate snapshot payloads. Source
errors are reported when the relevant operation reaches them: submodules fail
metadata access, LFS pointers fail content reads, and unrelated entries remain
usable. Listing a directory may report a submodule name without following it.

Local unit tests exercise demand counters, unvisited missing objects, cache
retention/eviction, policy isolation, inode lifetimes, and active large-file
spooling. Real-FUSE regression and million-file performance results must be
verified on the exact published revision in GitHub Actions. Consult the PR's
linked run for that verification; local tests alone are not a real-mount pass.
