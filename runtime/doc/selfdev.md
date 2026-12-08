# selfdev: durable development workflows (opt-in)

A runtime component for build, test and candidate workflows. It is off by
default. No workflow runs on load. It never installs binaries, restarts the
daemon or authorizes activation.

It plays no part in reloading the daemon. An agent reloads with the
`selfdev_reload` tool, which only a session with self-dev rights has
(`rustbucket --self-dev`, `/selfdev on`).

## Options

`rb.opt.selfdev = { enabled = false }`. Turn the helpers on in your user init:

```lua
rb.opt.selfdev.enabled = true
```

When on, the component registers the `selfdev.submit`, `selfdev.status` and
`selfdev.cancel` RPCs. The core has no Cargo, repository or target-directory
defaults.

## Defining a workflow

Register a workflow with `rb.selfdev.register(name, function(params) return
stages end)`:

```lua
rb.opt.selfdev.enabled = true

rb.selfdev.register("my-build", function(p)
  return {
    { name="test", program=p.runner, args={"test", "--locked"},
      env={PATH=p.path, HOME=p.home, CARGO_TARGET_DIR="build-output",
           CARGO_INCREMENTAL="0", CARGO_BUILD_JOBS="2"}, timeout_secs=3600 },
    { name="candidate", program=p.runner, args={"build", "--release", "--locked"},
      env={PATH=p.path, HOME=p.home, CARGO_TARGET_DIR="build-output",
           CARGO_INCREMENTAL="0", CARGO_BUILD_JOBS="2"}, timeout_secs=3600,
      artifacts={"build-output/release/rustbucket"} },
  }
end)
```

The caller chooses `runner` and the environment, not this module. On a
workstation `runner` can be this repository's `scripts/cargo`, which queues
concurrent builds behind a machine-wide cap (`RB_BUILD_SLOTS`, default 4) so
parallel worktrees cannot exhaust RAM; plain `cargo` works too, only without
the queue. That is not a shipped default. The example builds into the private snapshot's
`build-output` directory, without copying any existing build cache. For another
binary, change the artifact name. An external target may be configured in a
workflow, but retaining its executable requires an explicit stage copying only
that final file into a snapshot-relative artifact (not the build cache).

Stages declare an absolute `program`, `args`, explicit `env`, `timeout_secs`
and optional relative `artifacts`. Source declares `worktree`, `branch`,
`revision`, and a map of relative file names to SHA-256. Only reviewed,
declared regular source files are copied to the private candidate working
directory: no symlinks, build cache or common secret names. Stages run there,
not in the live worktree. Cargo and workstation wrappers are user workflow
policy, never core defaults.

## Submitting

From a session callback (command, RPC, or async task), with `dev` the module
`require("rb.selfdev")`, which `rb.selfdev` also gives you:

```lua
local dev = rb.selfdev
local status = dev.submit("my-build", "unique-operation-id", {
  worktree="/absolute/path/to/worktree", branch="my-branch",
  revision="full-revision-or-source-identity",
  inputs={ ["build-input"]="64-character-lowercase-sha256" },
}, {runner="/absolute/path/to/runner", path="/usr/bin:/bin", home="/home/user"})
local later = dev.status("unique-operation-id")
dev.cancel("unique-operation-id")
```

The core equivalents are `rb.development.submit(request)`, `.status(id)` and
`.cancel(id)`. `request` contains `operation_id`, `workflow`, `params`,
`source`, and `stages`. Each stage is `{name, program, args, env, timeout_secs,
artifacts}`. Optional `env` and `artifacts` default empty. **No ambient daemon
environment is inherited**. Programs must be absolute paths. A plugin must
declare each submitted program in `capabilities.process` (or `true`).

Admission is permission-gated and runs through ToolExecutor, including session
mode, approval, hooks and output caps. Plan mode refuses execution. Explicit
served tools are `development_submit`, `development_status`,
`development_cancel`. They are not advertised in default model prompts. A user
workflow can expose a Lua tool or command to a model explicitly if desired.

Work outlives a client disconnect while another client holds the session; the
session, and its work with it, ends when its last client leaves. Identical requests with the same operation
ID deduplicate. Conflicting reuse is refused. Cancel kills and reaps the
process group. After a daemon interruption, unfinished stages are marked
interrupted, never replayed.

Typed IPC (protocol 2 requests, usual request-id correlation):

* `DevelopmentSubmit {session_id, request}`
* `DevelopmentStatus {session_id, operation_id}`
* `DevelopmentCancel {session_id, operation_id}`
* All successful replies: `DevelopmentStatus {status}`.

Attach as the session input owner first. When enabled, the component also
registers `PluginRequest` methods `selfdev.submit`, `selfdev.status`,
`selfdev.cancel`. `submit` params are `{workflow,operation_id,source,params}`.
The shared handler seam is `Engine::run_development(session, DevelopmentOp)`.

## Durability and limits

`data_dir/development/journal.json` is fsynced before launch and after changes.
One worker runs stages serially, at most 32 unfinished operations, 128 retained
operation IDs, 16 stages/operation, 8 artifacts/operation, 8 KiB retained logs,
64 MiB/file, 32 MiB copied source/operation, 2048 declared input files,
256 KiB/request, 512 MiB declared candidate storage, one hour/stage and two hours
of declared time/operation. A full journal refuses new operations rather than
forgetting deduplication IDs. Same ID + identical session/request returns the
original operation. A conflicting request is refused. Jobs and disconnect
cleanup do not own these operations. Cancel persists intent then kills/reaps
the process group. Status may say cancelled before reaping finishes. Recovery
marks queued/running entries interrupted (outcome unknown) and **never replays**.

## Declared-input snapshot

Stages run in `candidate-<index>/source`, not in the live worktree. Declare
**every** required source file with its expected SHA-256: Cargo manifests/lock,
Rust sources, shipped plugins, build scripts and any chosen Cargo configuration.
No directory is recursively copied. Undeclared files are absent. Dependencies
in a configured HOME are external inputs, not included in the snapshot.
Descriptor-relative no-follow traversal rejects symlinks (including ancestor
symlinks) and non-regular inputs. Common secret names (`.env*`, `auth.json`,
`credentials.json`, `secrets.json`, `*.pem`, `*.key`) and `.git`, `target`, `_target`,
`node_modules`, `.cache` components are refused. This is not an exhaustive
secret detector: only declare reviewed source files. Copies are read-only and
hash-checked before/after each stage. Changing live files after copying does
not affect them. The 32 MiB bound applies to source copying, not compiler output.
The stage working directory is private, **not an OS sandbox or disk quota**.
An authorized arbitrary executable can access outside it or chmod its inputs.

## Exact candidate manifest contract

On success `data_dir/development/candidate-<journal-index>/manifest.json` is a
read-only serialized `rb_ipc::development::DevelopmentStatus`:

* `session_id`, complete `request` (workflow, stages, environment, declared
  source path/branch/revision/input hashes), `state: "succeeded"`;
* `provenance_sha256`: SHA-256 of serde JSON serialization of that request;
* `toolchain`: declared executable path to observed executable content SHA-256;
* `completed_stages`, `stage`, bounded `log`, `detail`;
* `artifacts`: `{stage, name, path, sha256, bytes, activation_eligible}`.

Artifact `path` is an absolute private create-new copy, never the mutable build
output. Its basename includes SHA-256, and it is read/execute-only. The manifest
is read-only, and directory permissions are private (0700). Read-only is **not a
security boundary against the same user**: consumers must rehash the opened
artifact, check byte count, and use that same opened content. No Git short
hash is a sufficient identity. Tool hashes are observations of the declared
program, not certificates for its dependencies or an Exec backend's wrapper.

**Every artifact currently has `activation_eligible: false`.** The snapshot
establishes exact declared file bytes but not a complete input closure: external
toolchains, dependencies, configuration, absolute arguments and Exec wrappers
remain unconfined. Branch/revision are caller declarations, not verified Git
claims. `verify_artifacts` checks content integrity then refuses activation.

The owner-terminal handoff API
requires a `handoff.rs::VerifiedCandidate` with exact `path`,
`sha256`, `protocol: u32`, nonempty `provenance` and verified
`reversible_checkpoint_format`. This manifest supplies path/hash and request
provenance, but deliberately supplies **no compatible protocol/checkpoint
certificate**. Do not cast it to `VerifiedCandidate` or infer those fields from
the running daemon. A trusted external verifier must establish input closure,
test the exact retained executable and attest protocol plus rollback-compatible
checkpoint format before handing it to the owner-authorized coordinator.
No submit/status/cancel operation restarts, installs, merges or pushes.
