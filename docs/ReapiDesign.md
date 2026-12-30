# REAPI High-Level Design

This document proposes adding an optional REAPI (Remote Execution API v2) backend to sccache. Teams that already run a REAPI farm could offload Rust compilation from small CI runners to the farm and share results across machines and checkouts through its Action Cache. Without REAPI configuration, sccache behaves as it does today. If a compile is unsupported or the farm can't be used, sccache compiles locally.

Turning REAPI on also changes how sccache prepares most local rustc compiles and some local C/C++ compiles. These changes affect the cache key, so those compiles can't reuse results cached without REAPI (see [Side effects](#side-effects)).

Unless stated otherwise, this document describes the proposed behavior of sccache with REAPI enabled.

The design draws on experiments with NativeLink and Buildbarn. Additional results and measurements may be shared in the tracking issue.

Terms:
- **Action:** one compile, described by the digests of its command and inputs.
- **Configured cache:** sccache's existing cache, on local disk by default or in a storage backend such as S3 or Redis.
- **Action Cache:** the REAPI service that stores action results by digest.
- **CAS** (content-addressable storage): holds inputs and outputs by digest.
- **Mapping:** a path mapping such as `--remap-path-prefix` or `-ffile-prefix-map`, which replaces a path prefix in the compiler's output.
- **Farm:** a REAPI server, such as Buildbarn or NativeLink, and its **workers**.
- **Worker's root:** the absolute directory a worker runs an action in.

"Both caches" and "neither cache" mean sccache's configured cache and the REAPI Action Cache.

Relevant links:
- Tracking issue: [mozilla/sccache#358](https://github.com/mozilla/sccache/issues/358)
- Protocol definitions: [bazelbuild/remote-apis](https://github.com/bazelbuild/remote-apis)
- Rust bindings: [bazel-remote-apis](https://crates.io/crates/bazel-remote-apis)
- Cargo tracking issue: [rust-lang/cargo#7468](https://github.com/rust-lang/cargo/issues/7468), REAPI support in Cargo itself
- Reference implementation: [wyeworks/sccache](https://github.com/wyeworks/sccache), an experimental implementation of the proposal that may differ from it.

## Why support both REAPI and sccache-dist?

sccache-dist provides its own scheduler and build servers, which come with sccache. It is a good fit for teams with spare machines and no build infrastructure.

Teams that already run a REAPI farm for Bazel or other tools can reuse the farm and its Action Cache without a separate cluster for sccache. The Action Cache shares results across machines and checkout paths, within the limits in [Paths, correctness and limitations](#paths-correctness-and-limitations).

Running a REAPI farm needs more infrastructure, including a CAS, which may be more than a small team wants to maintain (see [a comment on #358](https://github.com/mozilla/sccache/issues/358#issuecomment-469032196)). Both backends stay supported, and existing sccache-dist deployments keep working unchanged.

## Scope

- Rust crates compiled as rlibs.
- REAPI servers that support v2.1 or a later v2 version, BLAKE3 digests, the Action Cache and the CAS. Remote execution additionally requires the Execution service (see [REAPI server compatibility](#reapi-server-compatibility)).
- The initial implementation supports Linux and macOS clients. Remote execution requires Linux workers. How much of a build can run remotely depends on the client platform (see [Compiles that stay local](#compiles-that-stay-local)).
- C/C++ compiles from Cargo build scripts, such as those using the `cc` crate, with GCC or Clang on a Linux client.
- Fallback to local compiles when the farm is unavailable.
- Credentials: TLS with a custom CA, mTLS, a bearer token, static headers and [Bazel credential helpers](https://github.com/EngFlow/credential-helper-spec).

The initial implementation supports server-side mode only, since the REAPI client needs to share state across compiles (see [Client-side and server-side execution](#client-side-and-server-side-execution)).

## Dependencies and build configuration

REAPI support is introduced through an optional `reapi` Cargo feature, disabled by default. A binary can include both `reapi` and `dist-client`, but configuring both `[reapi]` and `dist.scheduler_url` is an error.

The feature uses these dependencies:
- `bazel-remote-apis` for REAPI message types and gRPC clients. The bindings are pre-generated, so building sccache doesn't require `protoc`.
- `tonic` and `prost` for gRPC and protobuf encoding.
- `rustls` for TLS.
- `flate2` for unpacking Linux toolchain archives on macOS clients.

The REAPI backend uses hyper 1 and sccache's existing Tokio runtime, avoiding duplicate dependency versions. All gRPC dependencies, including the `tonic` server features used by integration tests, are gated behind the `reapi` feature.

If `bazel-remote-apis` falls behind sccache's `tonic` or `prost` versions, sccache could maintain a copy of the REAPI protobuf definitions or the generated Rust bindings in its own repository, as suggested in [a comment on #358](https://github.com/mozilla/sccache/issues/358#issuecomment-7688019707).

Planned CI coverage includes:
- Unit tests with and without default features.
- A Windows build check.
- Integration tests against NativeLink and Buildbarn.

## Architecture and compilation flow

Today, sccache checks its configured cache before deciding where to compile. On a miss, it compiles locally or uses sccache-dist when available.

The REAPI backend preserves this order. A hit in sccache's configured cache avoids constructing a REAPI action, hashing its input tree and contacting the farm. sccache stores successful results from the farm alongside local results in its configured cache.

### Current flow

```mermaid
flowchart TD
    Invocation(["Compiler invocation from Cargo"]) --> Supported{"Supported?"}
    Supported -->|no| Uncached["Compile locally without caching"]
    Supported -->|yes| Key["Discover inputs and compute the sccache key"]
    Key --> Storage[("sccache's configured cache")]
    Storage -->|hit| Restore["Restore outputs"]
    Storage -->|miss| Distributable{"sccache-dist usable and<br/>the compile distributable?"}
    Distributable -->|no| Local["Compile locally"]
    Distributable -->|yes| Dist{"Run on sccache-dist"}
    Dist -->|success| Retrieve["Retrieve outputs"]
    Dist -->|"compile error, or fatal<br/>client or configuration error"| ReturnError["Return an error"]
    Dist -->|recoverable infrastructure failure| Local
    Local --> Store["Store a successful cacheable result"]
    Retrieve --> Store
    Store --> Done(["Return to Cargo"])
    Restore --> Done
    Uncached --> Done
    ReturnError --> Done

    classDef input fill:#4fc3f7,stroke:#01579b,color:#000
    classDef decision fill:#e0e0e0,stroke:#424242,color:#000
    classDef store fill:#ffb74d,stroke:#e65100,color:#000
    classDef action fill:#81c784,stroke:#1b5e20,color:#000
    class Invocation,Done input
    class Supported,Distributable,Dist decision
    class Storage store
    class Uncached,Key,Restore,Local,Retrieve,Store,ReturnError action
```

### Proposed executor interface

A compile goes through an executor in four steps:
1. **Declare requirements.** The executor states what it needs from the compilation. The REAPI executor requests path normalization so that builds on different machines can share Action Cache entries, and preprocessed source for eligible C/C++ compiles.
2. **Prepare the compilation.** The compiler pipeline meets those requirements, keeping line markers for sccache-dist or normalizing paths for REAPI.
3. **Compute the cache key.** Before the cache lookup, the pipeline adds every preparation step that affects outputs to the cache key, so a compile prepared for REAPI and the same compile prepared without REAPI get separate entries.
4. **Execute on a cache miss.** Depending on the configured executor:
    - Local: compile on the client machine.
    - sccache-dist: compile remotely when the compile can be distributed, otherwise locally.
    - REAPI: check the farm's Action Cache before deciding where to compile (see [REAPI flow](#reapi-flow)).

sccache caches successful results in its configured cache, including local fallbacks, only when they match the prepared compilation. If the command changes in a way that could affect the output, sccache returns the result to Cargo without caching it.

```mermaid
flowchart TD
    Parse(["Compiler argument parsing"]) --> Requirements["Read the executor's requirements"]
    Requirements --> Prepare["Compiler preparation"]
    Prepare --> Key["Compute the final cache key"]
    Key --> Storage[("sccache's configured cache")]
    Storage -->|hit| Restore["Restore outputs"]
    Storage -->|miss| Executor{"Configured compile executor"}
    Executor --> Local["Local"]
    Executor --> Dist["sccache-dist"]
    Executor --> Reapi["REAPI"]

    classDef input fill:#4fc3f7,stroke:#01579b,color:#000
    classDef decision fill:#e0e0e0,stroke:#424242,color:#000
    classDef store fill:#ffb74d,stroke:#e65100,color:#000
    classDef action fill:#81c784,stroke:#1b5e20,color:#000
    class Parse input
    class Executor decision
    class Storage store
    class Requirements,Prepare,Key,Restore,Local,Dist,Reapi action
```

Through `LocalExecutionContext`, executors can create commands, share the jobserver, forward rustc's early `.rmeta` notifications, and start nested compiles, such as those nvcc runs.

The interface, in outline:

```rust
#[async_trait]
pub trait CompileExecutor: Send + Sync {
    /// What this executor needs from this compilation, in compiler terms.
    async fn requirements(&self, compilation: &ParsedCompilation) -> CompilationRequirements;

    /// Runs a prepared compilation on a cache miss and leaves successful outputs at their
    /// local paths.
    async fn execute(
        &self,
        compilation: PreparedCompilation,
        local: &LocalExecutionContext,
    ) -> Result<CompileOutcome>;
}
```

The types are illustrative. Their exact shape and ownership are left to the implementation.

The design rests on these choices:
- Executors describe what they need from the compiler without specifying how the compiler pipeline provides it. Today sccache-dist's `may_dist` and `rewrite_includes_only` choose how sccache preprocesses, and the key hashes the preprocessed output. Requirements replace them with terms any executor can use.
- The interface doesn't depend on the sccache daemon. Local compiles, fallbacks included, get the operations they need through the `LocalExecutionContext`, so the same interface also suits [client-side mode](#client-side-and-server-side-execution).
- Backend-specific action construction, such as turning a compile into a REAPI action, stays in that backend.

The interface is small. It doesn't expose types specific to REAPI or sccache-dist, or try to provide a general framework for remote execution.

sccache selects one of three executors based on its configuration. Each executor specifies which preparation steps apply before the cache lookup.

#### Local executor

The local executor uses sccache's existing local compile flow and requests no additional preparation.

#### sccache-dist executor

The sccache-dist executor asks the preprocessor to preserve the line markers and whitespace that local preprocessing drops.

When `rewrite_includes_only` is enabled and the compiler arguments permit it, the client handles preprocessing directives and leaves macro expansion to the build server.

Today, sccache's compiler pipeline decides whether to distribute a compile, runs it remotely and handles its failures. The proposed interface moves these responsibilities into the sccache-dist executor. The scheduler, the build servers and their protocol stay unchanged.

#### REAPI executor

The REAPI executor requests [path normalization](#path-normalization). On Linux clients, it also requires eligible C/C++ compiles to use the [preprocessed source](#matching-local-and-remote-cc-inputs).

To determine which preparation steps apply, the executor inspects the compiler arguments and may query the compiler locally without compiling. For example, it runs `clang -###` with the build's compiler arguments to check whether clang loads a target-specific configuration file. If it does, the compile stays local and skips preparation for remote execution.

The REAPI executor keeps cache access separate from execution, so clients can look up and reuse cached results without running compiles remotely (see [Separating caching from remote execution](#separating-caching-from-remote-execution)).

### Client-side and server-side execution

In server-side mode, the default, the sccache daemon runs the compiler. In client-side mode, the CLI runs the compiler and relies on the daemon for shared services. [Architecture.md](Architecture.md) anticipates that client-side mode will eventually be the only supported mode.

Client-side mode doesn't support remote compiles, sccache-dist included. The proposed executor interface could support both REAPI and sccache-dist in either mode, removing one obstacle to retiring server-side mode. It would also give remote backends a common way to decide when to compile locally (see [Scheduling local and remote compiles](#scheduling-local-and-remote-compiles)).

**Initial support:** enabling REAPI selects server-side mode. The daemon calls the executor directly and shares gRPC channels, credential helper results, the CAS digests known to be present, [worker checks](#worker-check), [slots](#scheduling-local-and-remote-compiles) and [pauses](#failures) across compiles.

**Proposed client-side support (outside the initial scope):** each CLI invocation would build an action and send it to the daemon over IPC for an Action Cache lookup or remote execution. The daemon would keep the connection to the farm and all shared state, so slots and pauses would apply across CLI invocations. If the daemon couldn't respond, the CLI would compile locally.

### REAPI flow

On a miss in sccache's configured cache, the REAPI executor looks up the action in the Action Cache. If there's no usable result, it [chooses where to compile](#choosing-where-to-compile).

While [Action Cache lookups are paused](#failures), sccache compiles locally. If the [worker check](#worker-check) detects an incompatibility, sccache disables remote execution for the affected Rust toolchain and target combination or for the affected C/C++ toolchain. An [execution pause](#failures) disables it for all toolchains. Neither prevents Action Cache lookups.

```mermaid
flowchart TD
    Miss(["Cache miss"]) --> Eligible{"Can sccache look up<br/>this action?"}
    Eligible -->|no| Local["Compile locally"]
    Eligible -->|yes| ActionCache[("REAPI Action Cache")]
    ActionCache -->|lookup failed| Local
    ActionCache -->|successful hit| FetchHit["Fetch the hit's outputs"]
    ActionCache -->|miss or cached failed result| Where{"Where to compile?"}
    FetchHit -->|outputs missing from CAS| Where
    FetchHit -->|other fetch or check failure| Local
    FetchHit -->|fetched and checked| Store
    Where -->|"local placement or<br/>execution unavailable"| Local
    Where -->|remote execution| Upload["Upload missing inputs<br/>and toolchain to CAS"]
    Upload -->|upload failed| Local
    Upload --> Execute{"Execute on a worker"}
    Execute -->|success| Fetch["Fetch the worker's outputs"]
    Execute -->|"compile error,<br/>RPC failure,<br/>deadline,<br/>worker failure,<br/>or farm queue timeout"| Local
    Fetch -->|fetch or check failure| Local
    Fetch -->|fetched and checked| Store["Store the result<br/>in sccache's configured cache"]
    Local -->|"successful and cacheable"| Store
    Local -->|"failed, or outputs can differ<br/>from the prepared compilation"| Done
    Store --> Done(["Return to Cargo"])

    classDef input fill:#4fc3f7,stroke:#01579b,color:#000
    classDef decision fill:#e0e0e0,stroke:#424242,color:#000
    classDef store fill:#ffb74d,stroke:#e65100,color:#000
    classDef action fill:#81c784,stroke:#1b5e20,color:#000
    class Miss,Done input
    class Eligible,Where,Execute decision
    class ActionCache store
    class Local,FetchHit,Upload,Fetch,Store action
```

If a compile fails on a worker, sccache retries it locally. This protects against failures that happen only on the worker, such as a file or directory sccache left out of the action. sccache-dist returns the build server's error directly, which can fail builds that would succeed locally, as happened in [#3031](https://github.com/mozilla/sccache/issues/3031) (since fixed).

For eligible C/C++ compiles, sccache uses the [preprocessed source](#matching-local-and-remote-cc-inputs) both locally and remotely. If the local compile fails to produce an object file, sccache retries with the original compiler command to rule out a failure caused by compile preparation.

For a persistent compiler error, the number and order of compile attempts depend on the language and where the compile starts (see [Scheduling local and remote compiles](#scheduling-local-and-remote-compiles)).

**Rust:**

| Where the compile starts | Attempts | Sequence |
|---|---|---|
| On a worker | 2 | Remote → local |
| Locally | 1 | Local |

**C/C++:**

| Where the compile starts | Attempts | Sequence |
|---|---|---|
| On a worker | 3 | Remote → local from preprocessed source → original command |
| Locally | 2 | Local from preprocessed source → original command |

In the initial implementation, there's no setting to skip the local retry and get the worker's error directly (see [Potential future work](#potential-future-work)).

sccache treats Action Cache results with a non-zero exit code as misses, because they may reflect a temporary worker failure.

Where results are stored:
- sccache stores successful local fallback results in its configured cache when they match the [prepared compilation](#proposed-executor-interface).
- Only remote executions populate the REAPI Action Cache. Clients never write to it.

### Separating caching from remote execution

The REAPI executor has three parts:
- Action construction turns a prepared compilation into an action: its input tree, command and platform properties, and the action's digest.
- The cache client looks up the Action Cache, transfers blobs to and from the CAS, and checks results.
- The execution client submits actions and monitors their progress.

With `on_miss = "local"` in `[reapi]`, sccache reuses Action Cache hits and compiles misses locally. This allows clients to use a cache-only server or read-only credentials, provided a farm has already populated the Action Cache.

Publishing locally compiled results to the Action Cache is outside the scope of this design. It would require a policy for who can publish results, how to verify them, whether they match what a worker would produce, and whether developers and CI can safely share them. Clients with read-only access must still trust the producers of cached results.

### Cache keys and digest reuse

Both caches use BLAKE3 to compute their keys (see [REAPI server compatibility](#reapi-server-compatibility)), but they hash different inputs:

- sccache's configured cache already hashes compiler-specific inputs, such as compiler arguments and source files.
- The REAPI Action Cache uses the digest of the serialized action, which includes the command, input tree and platform properties.

Using BLAKE3 allows the REAPI executor to reuse file hashes that sccache already computes for its configured cache key, including those of Rust source files and rlib dependencies. Files that sccache hashes differently, such as static libraries, need a separate digest.

The REAPI executor persists file digests, including those of toolchain files, to avoid rehashing unchanged files across compiles and sccache daemon restarts. It checks file metadata before reusing a digest.

Separately, the cache client keeps track of which blobs are already present in the CAS to avoid repeated queries to the farm.

Builds can share Action Cache results only when their `instance_name`, `salt`, toolchain, inputs, arguments, tracked environment variables and platform properties match. If a dependency [embeds a local path](#embedded-local-paths-and-cache-reuse) in its output, that path must also match across builds.

`salt` is an optional `[reapi]` value that sccache adds to each action, so it is part of the action's digest. Changing it prevents reuse of earlier Action Cache entries, which can be useful after changes to the worker environment or after bad results reach the Action Cache.

Changing `salt` has no effect on sccache's configured cache, because its key doesn't include `salt`, so bad results already stored there remain until that cache is cleared.

### Scheduling local and remote compiles

When neither cache has a usable result, sccache can run an eligible compile locally or on the farm (see [#617](https://github.com/mozilla/sccache/issues/617)).

With REAPI enabled, sccache sends eligible misses to the farm by default. Setting `local_slots` makes sccache prefer a local compile whenever a local slot is free. Setting `on_miss = "local"` turns off remote execution. Two optional settings add limits:
- `remote_slots` limits how many remote executions sccache waits for at once.
- `local_slots` limits how many compiles that go through sccache run locally at once.

#### Choosing where to compile

```mermaid
flowchart TD
    Miss(["Eligible miss"]) --> OnMiss{"on_miss = local?"}
    OnMiss -->|yes| Fallback
    OnMiss -->|no| LocalFree{"local_slots set and<br/>a local slot free?"}
    LocalFree -->|yes| Local["Compile locally"]
    LocalFree -->|no| RemoteFree{"Remote slot free?"}
    RemoteFree -->|yes| Farm["Execute on the farm"]
    RemoteFree -->|no| Wait["Wait for a remote slot or,<br/>if configured, a local slot"]
    Wait -->|local slot| Local
    Wait -->|remote slot| Farm
    Wait -->|queue_timeout_secs| Fallback["Compile locally, after a local<br/>slot if local_slots is set"]
    Farm -->|queued longer than<br/>queue_timeout_secs| Fallback

    classDef input fill:#4fc3f7,stroke:#01579b,color:#000
    classDef decision fill:#e0e0e0,stroke:#424242,color:#000
    classDef action fill:#81c784,stroke:#1b5e20,color:#000
    class Miss input
    class OnMiss,LocalFree,RemoteFree decision
    class Local,Farm,Wait,Fallback action
```

`queue_timeout_secs` applies independently to two stages:
- the wait for a local or remote slot while sccache decides where to compile;
- the time the farm reports an execution as queued, before a worker starts it.

If either wait expires, sccache falls back to local compilation. When `local_slots` is set, it waits for a local slot without a timeout.

When an action exceeds the farm queue timeout, sccache stops waiting for the action and frees its remote slot on the client. The farm may still execute the action and populate the Action Cache.

#### Work that runs locally

`local_slots` applies to all local work that goes through sccache, including misses with `on_miss = "local"`, links and proc-macro compiles.

Cargo runs build scripts directly, so the limit doesn't apply to the scripts themselves or to compilers and linkers they invoke without sccache.

#### Enforcing local slot limits across CLI invocations

Today, the sccache CLI runs uncached work, such as linking, outside the daemon's slot limits. With a high Cargo `-j` to keep workers busy, many linkers can therefore run at once and overload the client machine.

In the initial implementation, when `local_slots` is configured, the daemon reserves a local slot before letting the CLI start uncached work, and releases it when the CLI disconnects, including after an unexpected exit.

This requires a change to the CLI-daemon protocol. The same mechanism could enforce `local_slots` if REAPI support is extended to client-side mode.

#### Open questions on local slots

**Nested invocations:** a compiler running through sccache may run another tool that also runs through sccache. For example, with `local_slots = 1`, a compiler could hold the only slot while waiting for a linker that needs the same slot, so neither would finish.

The initial implementation needs to handle nested invocations without deadlocking. How should sccache enforce `local_slots` in this case?

**Indefinite waits:** acquiring a local slot has no timeout, so if all processes holding local slots hang, later work that needs a slot can't make progress.

Should sccache impose a timeout when acquiring a local slot? If so, should it let the work run beyond `local_slots` or fail it?

## Example configuration

Configuration names and defaults may change. Machines that share Action Cache entries must use the same `salt` or leave it unset (see [Cache keys and digest reuse](#cache-keys-and-digest-reuse)).

**CI machines:** leave `local_slots` unset to maximize Action Cache reuse across clients, since locally compiled results aren't published to the Action Cache. Eligible misses run on the farm, subject to `remote_slots` and `queue_timeout_secs`. The CI machine handles [compiles that stay local](#compiles-that-stay-local) and local fallbacks:

```toml
[reapi]
endpoint = "grpcs://<your-farm>:443"
instance_name = "<if required by the service>"
auth_token_file = "<path to configured credentials>"
remote_slots = 32             # optional
queue_timeout_secs = 60       # optional
# salt = "<shared value>"     # optional

[reapi.platform]
OSFamily = "linux"
```

**Developer machines:** set `local_slots` below Cargo's `-j` to use local cores first and send the rest to the farm:

```toml
[reapi]
endpoint = "grpcs://<your-farm>:443"
instance_name = "<if required by the service>"
auth_token_file = "<path to configured credentials>"
# Uncomment to reuse results without executing on the farm.
# on_miss = "local"
local_slots = 8               # below Cargo's -j, such as the core count with a higher -j
remote_slots = 32             # optional
# salt = "<shared value>"     # the same value as on the machines that fill the Action Cache

[reapi.platform]
OSFamily = "linux"
```

For example, with `-j 16` and `local_slots = 8`, up to eight compiles run locally while other eligible compiles run on the farm. If `local_slots` is equal to or greater than `-j`, a single Cargo build compiles all its misses locally, assuming no other work occupies local slots.

For untrusted builds, such as CI for pull requests from forks, set `on_miss = "local"` and give them credentials as described in [Trust](#trust).

## Compiles that stay local

### Rust crates

- **Proc macros:** rustc links a proc macro with the client's linker, which the action's inputs don't include. Where possible, sccache [normalizes their paths](#path-normalization), so that dependent crates can share Action Cache entries across checkouts. This applies even when proc-macro caching is off. Caching them still requires `SCCACHE_CACHE_PROC_MACROS=1` ([#3135](https://github.com/mozilla/sccache/pull/3135)).
- **Crates that load proc macros, on clients that don't run Linux:** a proc macro is a library for the client's OS. A Linux client's proc macros load on its workers, which run the client's own rustc.
- **Staticlibs:** a staticlib bundles object code from all its dependencies and from std, which the action's inputs don't include.
- **Linker-plugin LTO:** Cargo passes `-C linker-plugin-lto` to dependencies when the profile turns on LTO. The resulting LLVM bitcode can contain a path in a form that the [scan for the worker's root](#detecting-the-workers-root-in-outputs) doesn't find.
- **Incrementally compiled crates:** sccache doesn't cache them by default (see the [README](../README.md#rust)). The incremental directory is local state, so even with `SCCACHE_ALLOW_INCREMENTAL=cache` they compile locally, as they do with sccache-dist.

### Other Rust compiles that stay local

- **rustc drivers:** the worker runs rustc directly, so it wouldn't reproduce the additional behavior of drivers such as clippy-driver.
- **rustc without a commit hash:** the [worker check](#worker-check) uses this hash to verify that the client and the worker run the same rustc revision.
- **Native CPU settings:** `-C target-cpu=native` and `-Z tune-cpu=native` depend on the CPU of the machine running the compiler, which may differ between the client and the worker.
- **Profile-guided optimization (PGO):** the initial implementation doesn't include profile files in the action's inputs.
- **Custom target specifications:** the initial implementation doesn't include custom target files in the action's inputs. Compiles that specify a custom target file or set `RUST_TARGET_PATH` therefore stay local.
- **Unsupported path mappings:** the REAPI executor can't translate some mappings to worker paths without changing their effect (see [Compiles without path normalization](#compiles-without-path-normalization)).
- **Inputs or outputs outside the current working directory (cwd) and Cargo's build dir:** the initial implementation can only map paths under these directories into the worker's filesystem.

### C/C++ compiles

Remote C/C++ compiles require a Linux client, because workers run the compiler and helper programs uploaded by the client. For Rust, macOS clients can supply a separate Linux toolchain. The initial implementation doesn't support this for C/C++.

Even on Linux clients, these stay local:
- **Standalone assembly, archiving and linking:** the initial implementation only compiles C/C++ source files into object files.
- **More than one source file in one invocation:** each remote action handles a single source file.
- **Clang configuration files and precompiled headers:** they add inputs that remote actions don't include. The REAPI executor checks for these inputs. It looks for configuration files using the build's target options, such as `--target` and `-m32`, because clang can load different configuration files depending on the target.
- **Targets picked by the compiler's name:** clang takes the target from a name such as `x86_64-linux-gnu-clang`. Workers run the compiler by its resolved path, which doesn't carry that name, so compiles whose name picks a different target from the resolved compiler stay local in the initial implementation.
- **Assembler options:** compiles with `-fno-integrated-as` or `-no-integrated-as` stay local. With clang, these options select an external assembler that the [worker check](#worker-check) doesn't verify.
- **Native CPU settings:** `-march=native`, `-mcpu=native` and `-mtune=native` depend on the client's CPU, which may differ from the worker's.
- **Coverage and other options that write additional files:** the initial implementation only handles object files and dependency files.
- **Other options that read additional files:** those files may be unavailable on the worker.

### Uncached work and cache bypass

- Linking, binary targets and build-script execution, which sccache doesn't cache.
- Builds with `SCCACHE_RECACHE` or `SCCACHE_NO_CACHE` set. They also skip the REAPI Action Cache lookup.

## Data transfer, failure handling and security

### REAPI server compatibility

When connecting, the REAPI executor checks that the server meets the requirements in [Scope](#scope), including which digest functions it supports. If the server doesn't meet them, for example because it doesn't support BLAKE3, sccache compiles locally and reports why.

The tested versions of NativeLink and Buildbarn support BLAKE3 for caching and execution, although both default to SHA-256. Feedback from users whose farms require SHA-256 would help determine whether to add it as an alternative to BLAKE3.

sccache splits uploads to fit the server's batch limit and sends larger files through ByteStream. A server without execution support still serves Action Cache lookups and CAS downloads, and sccache compiles misses locally.

Servers can report the same problem with different error codes. sccache compiles locally on an error it doesn't recognize.

### What sccache sends to the farm

**Inputs:** for remote execution, sccache uploads any of the following inputs that are missing from the CAS. Action Cache lookups don't require uploading these files.
- Rust: the toolchain, source and dependency files, the compiler arguments, and the values of the environment variables the compile tracks.
- C/C++: the source preprocessed on the client, the compiler arguments, the compiler, its helper programs and their shared libraries.

**Request metadata:** each request includes `RequestMetadata` identifying sccache, its version and the current sccache daemon. Requests associated with an action also include its ID, so operators can distinguish between daemon runs and individual actions.

**Visibility:** farm operators can access all data sccache sends. Compiler arguments and environment variable values may contain secrets. Protecting this data from farm operators is outside the scope of this design.

### Toolchains and workers

#### Linux clients

The REAPI executor uploads the Rust compiler and sysroot to the CAS, transferring only the files the server doesn't already have. Later compiles reuse these files while they remain in the CAS. The compiler is part of the action's key.

The initial implementation supports only Rust toolchains installed through rustup. Distribution-provided toolchains may depend on shared libraries that the REAPI executor doesn't upload.

#### macOS clients

Linux workers can't run the Rust compiler installed on a macOS client. Instead, macOS clients must provide a gzip-compressed tar archive containing a Linux version of rustc and the Rust standard library for the macOS target, such as `aarch64-apple-darwin`. The compiler version must match the client's.

The worker uses the Linux compiler to produce outputs for the macOS target. sccache compares the names and sizes of the target's standard library files (`.rlib` and `.rmeta`) in the archive with those installed on the client. If they don't match, sccache compiles locally.

Specify the archive path in a `[[dist.toolchains]]` entry with `type = "path_override"`, as described in [DistributedQuickstart.md](DistributedQuickstart.md). REAPI reuses this table because it needs the same toolchain information as sccache-dist. This avoids duplicating configuration and lets users reuse existing toolchain definitions, without configuring an sccache-dist scheduler.

#### Worker requirements

Workers must be able to run the compiler and helper programs uploaded by the client. The worker environment must provide:
- `/bin/sh`.
- A tool that can search binary files, such as `grep`, for the [worker-root scan](#detecting-the-workers-root-in-outputs).
- For Rust, a glibc that meets the uploaded compiler's minimum requirements.
- For C/C++, a glibc at least as recent as the client's, since the worker supplies glibc while the client supplies the compiler and its other libraries.

On farms with multiple CPU architectures, use a `[reapi.platform]` property such as `Arch` to select compatible workers.

### Worker check

Before a toolchain's first remote compile, sccache checks that a worker can run it. For Rust, it checks each toolchain and target combination separately. For C/C++, it checks each toolchain once, using its default target. Action Cache lookups don't need this check, so clients with `on_miss = "local"` never run it.

| Language | Check |
|---|---|
| Rust | Run `rustc -vV` on the worker and compare its commit hash with the local rustc's. |
| C/C++ | Compare the compiler's target, version and helper programs (such as `cc1` and `as`) on the client and the worker. Compile a minimal source on both to check that each toolchain can produce an object file. |

C/C++ toolchains need more checks than rustc, because the compiler runs helper programs whose availability and behavior depend on the worker's environment. A compiler can report its version and still fail to compile, for example when `cc1` is missing or a shared library is incompatible. Compiling a minimal source runs the compiler, its code generation and the assembler. It's a basic smoke test and doesn't guarantee that every compile succeeds.

For both languages, the worker check also verifies that the worker can search binary files for its root (see [Detecting the worker's root in outputs](#detecting-the-workers-root-in-outputs)). If it can't, sccache reports the missing capability and treats the worker environment as incompatible.

An unsuccessful worker check has one of two outcomes:
- **Incompatible toolchain or worker environment:** the compiler can't run successfully, the client and the worker report different results, or the worker lacks a required tool. sccache disables remote execution until the daemon stops. For Rust, this applies to the affected toolchain and target. For C/C++, it applies to all targets and ABIs of that toolchain.
- **Inconclusive check:** sccache can't complete the check because of an infrastructure failure, such as an RPC error. It runs the check again on the next miss it sends to a worker. It isn't retried during an [execution pause](#failures).

**C/C++ targets and ABIs:** the check doesn't repeat for each target or ABI (such as `--target` or `-m32`).

The client preprocesses the source, so workers don't need the target's headers. The tested clang configurations used the integrated assembler, and the tested gcc ABIs (`-mabi`) used the same `cc1` and `as`.

In the tested configurations without target-specific clang configuration files, remote and local compiles produced identical objects regardless of which target or ABI was compiled first.

Compiles that the worker can't reproduce, such as those that load a target-specific clang configuration file, stay local (see [C/C++ compiles](#cc-compiles)).

### Failures

**RPC deadlines and retries:** each RPC has a deadline. For transient failures, such as a busy or restarting server, sccache retries the request, waiting for the delay the server recommends when it provides one and backing off exponentially otherwise. If the retries fail or would exceed the deadline, sccache compiles locally and reports why.

**Connection failures:** if sccache can't connect to the farm, it temporarily suspends connection attempts and compiles locally. Repeated connection failures increase the delay between attempts.

**Repeated lookup and execution failures:** after repeated failures, sccache temporarily suspends the affected operation:
- Action Cache lookups after repeated lookup failures.
- Remote execution after repeated upload or execution failures, farm queue timeouts, or executions that pass the execution deadline, which also covers uploads and queueing. An action that runs out of time on a worker doesn't count, since it can be a slow compile.

When a pause expires, sccache lets the next eligible compile try the affected operation. If it succeeds, normal operation resumes. Otherwise, sccache increases the pause up to a maximum duration. This continues as long as failures persist. Compiles that would need the paused operation fall back to local compilation.

If no worker matches a request, sccache treats it as an execution failure. A later compile may succeed if the farm has since started a matching worker.

**Interrupted executions:** if the connection drops while an action is running, sccache uses `WaitExecution` to reconnect to the existing operation. If the server no longer recognizes it, sccache resubmits the action through `Execute`, as the REAPI specification recommends.

Reconnecting doesn't reset the farm queue timeout. If repeated recovery attempts make no progress or the execution deadline expires, sccache compiles locally.

**Inputs missing from the CAS:** the farm may evict inputs that sccache uploaded earlier, including toolchain files, source files and compiled dependencies. If an execution fails because inputs are missing, sccache checks which inputs are still available, uploads the missing ones and retries once. If the retry fails, it compiles locally.

**Files changed after hashing:** sccache verifies file contents against their digests before uploading them. If a file has changed since it was hashed, sccache discards the stale digest and compiles locally.

### Credentials

sccache reads credentials from trusted user configuration. The REAPI service controls access to the CAS, Action Cache and remote execution.

If authentication fails or the farm denies read access to the Action Cache or the CAS, sccache stops using the farm.

If the farm denies only uploads or remote execution, sccache continues to reuse Action Cache results and compiles misses locally.

In both cases, sccache retries the affected operations when the credentials change or the sccache daemon restarts.

When the scheduler rejects credentials, sccache-dist fails the compile. The REAPI backend would instead fall back to local compiles, preventing an expired CI token from breaking the build. The reason would appear in `sccache --show-stats` and be logged at the warn level.

### Trust

#### Shared Action Cache

Clients control the toolchain, inputs and commands that workers run. Anyone who can execute actions can therefore influence the results stored in the Action Cache.

Clients must trust everyone who can execute actions or write to the shared Action Cache. Use `grpcs://` and a farm that restricts Action Cache writes to its workers.

#### Untrusted builds

Untrusted builds, such as CI runs for pull requests from forks, need a separate instance or read-only credentials that prevent uploads, Action Cache writes and remote execution.

Read access to the CAS may expose all cached outputs and, depending on the service's permissions, uploaded sources and toolchains. Give untrusted builds access only to an instance containing data they are allowed to read. Otherwise, deny access entirely.

`on_miss = "local"` controls what sccache requests. It doesn't limit what the credentials allow.

#### Worker isolation

Workers run client-supplied code, including compilers and proc macros. The farm should run each action in a separate sandbox without network access or cloud credentials.

Proc macros can read files and environment variables on the worker that rustc doesn't track in its dep-info. These inputs are missing from the action key. Minimal worker images limit what proc macros can access.

### Checks on results

Before using a result from the farm, sccache:
- Verifies inline outputs against their digests.
- Accepts only declared outputs and rejects output symlinks.
- Limits the size of compiler output, output files and farm responses. If any limit is exceeded, sccache compiles locally.
- Strips terminal control sequences from compiler output, except those used for colors.

To stop reusing bad results from the Action Cache, change [`salt`](#cache-keys-and-digest-reuse). Results already stored in sccache's configured cache remain until that cache is cleared.

## Paths, correctness and limitations

### Path normalization

Actions use paths relative to the worker's root. The REAPI executor requests path normalization to reduce differences in compiler output caused by the location of a build. Rust compiles use `--remap-path-prefix`, while eligible C/C++ compiles use `-ffile-prefix-map` (see [Matching local and remote C/C++ inputs](#matching-local-and-remote-cc-inputs)). This helps dependent crates share Action Cache entries across machines.

sccache applies the same normalization when falling back to local compilation. Otherwise, switching between local and remote compilation could change the output and cause cache misses for dependent crates.

Cache reuse still depends on deterministic compiler output (see [rustc non-determinism](#rustc-non-determinism)). A local path embedded anywhere in the dependency chain can still prevent a cache hit (see [Embedded local paths and cache reuse](#embedded-local-paths-and-cache-reuse)).

Path normalization is part of [compile preparation](#proposed-executor-interface). In the initial implementation, only the REAPI executor requests it.

#### Why sccache adds its own mappings

Proc-macro libraries are inputs to every crate that uses them, so a path embedded in one changes the action of each dependent crate.

Cargo's `profile.trim-paths = "all"` can make proc-macro libraries independent of checkout and cargo home paths (see [a comment on #358](https://github.com/mozilla/sccache/issues/358#issuecomment-7703842829)).

Relying on Cargo alone would require projects to enable `trim-paths` and use a Cargo version that supports it. By adding its own `--remap-path-prefix` arguments, sccache allows builds to share Action Cache entries across checkouts without changing their Cargo configuration.

Whether `trim-paths` can later replace the sccache-generated mappings, so that builds with the same compiler inputs and settings also reuse entries in sccache's configured cache, remains open.

#### Rust path normalization

- **sccache-generated mappings:** `--remap-path-prefix` maps the cwd to `.` and Cargo's build dir to `.sccache-build`. The build dir is the target dir unless `build.build-dir` is set.
- **Build-supplied mappings:** sccache translates mappings from Cargo's `trim-paths` or `RUSTFLAGS` to worker paths, and passes them after the sccache-generated mappings so that they take precedence where they match.
- **Sysroot without rust-src:** sccache creates a sysroot of symlinks that excludes rust-src, keeping standard library source paths under `/rustc/<commit>`, as on the worker.
- **Compiler output:** sccache replaces worker paths with their local equivalents in the compiler's output.

With REAPI enabled, sccache normalizes paths for the rustc compiles it maps, whether local or remote, and for proc macros, even when proc-macro caching is disabled. Both use the same path mappings and sysroot. This allows crates that depend on proc macros to share Action Cache entries across checkouts, Cargo homes and rustup installations, provided the proc-macro libraries are otherwise identical.

With `SCCACHE_CACHE_PROC_MACROS=1`, sccache already hashes the linker as part of the proc macro's cache key. Enabling REAPI adds path normalization to that key.

#### Compiles without path normalization

These compiles run locally with their original compiler arguments:
- Compiles through rustc drivers such as clippy-driver.
- Compiles sccache doesn't map:
    - a build script's rustc with its output in `OUT_DIR`;
    - compiles whose output dir falls outside Cargo's build-dir layout;
    - compiles whose build dir contains the cwd.
- Compiles for which sccache can't copy the sysroot.
- Proc macros that specify their own `--sysroot`.
- Compiles with path mappings that sccache can't reproduce in the worker's filesystem:
    - a `--remap-path-scope` other than `all`;
    - a mapping with a relative source prefix, a path containing `..`, or a path that isn't UTF-8;
    - a mapping whose replacement would contain `=` on the worker;
    - `-Z remap-cwd-prefix`.

#### Basedirs and sccache's cache key

With REAPI enabled, sccache's configured cache should hit across checkouts and target dirs only where the compiles' path mappings and other inputs that affect compiler output are equivalent. In those cases it keeps the hits that sccache gets without REAPI, apart from the additional misses described below.

As without REAPI, sccache takes its base directories (basedirs) from its configuration, unless the compile overrides them through `SCCACHE_BASEDIRS`. With `SCCACHE_BASEDIRS_GIT_ROOT` enabled, it also includes the roots of the git working trees containing the cwd and the output dir.

Without basedirs, sccache's cache key includes the cwd and other absolute paths. Its configured cache can therefore only reuse results within the same checkout, and reuse across checkouts relies on the Action Cache.

##### How path mappings affect the cache key

A path mapping consists of a source prefix and a replacement. For example, `/checkout=/virtual` rewrites `/checkout/src/main.rs` to `/virtual/src/main.rs`.

Suppose a project lives in `/checkout` and its dependencies in `/cargo`, both configured as basedirs. Consider two builds of the project, one with `/checkout=/virtual`, which rewrites the project's source paths, and one with `/cargo=/virtual`, which rewrites its dependencies' paths.

If sccache recorded each source prefix relative to its own basedir, both mappings would become `.=/virtual` in the cache key. The two builds could then share a cache entry even though the compiler produces different paths in their outputs.

To avoid this, sccache preserves the order and replacements of the mappings added during compile preparation, and records each source prefix according to the first applicable rule:
1. **Inside Cargo's build dir:** record the prefix relative to the build dir, which path normalization maps to `.sccache-build`.
2. **Under the same basedir as the cwd:** record the prefix relative to that basedir. If several basedirs match, sccache uses the longest one for each path.
3. **Otherwise:** record the full prefix.

In the example, the build runs in `/checkout`:

| Mapping | Paths affected | Source prefix in the cache key |
|---|---|---|
| `/checkout=/virtual` | The project's sources | `.` (rule 2) |
| `/cargo=/virtual` | Its dependencies | `/cargo` (rule 3) |

##### When path mappings cause additional cache misses

Suppose a build maps `/repo` to `/virtual`. If Cargo writes its outputs to `/repo/target`, the mapping changes that path to `/virtual/target`. If Cargo writes to `/tmp/target`, the path stays unchanged. The compiler can therefore embed different paths in its outputs even when both builds use the same mapping.

With REAPI enabled, sccache includes in its cache key the effect of each build-supplied mapping on paths under the cwd and the build dir. As a result, builds that would otherwise share a cache entry can miss in these cases:
- **Different target dir layouts:** a mapping of the checkout covers the target dir in one build and leaves it outside the mapping in another, as in the example above.
- **Different target dirs within the same checkout:** a mapping covers either target dir.
- **Mappings of other basedirs:** a mapping covers a source in another basedir, such as cargo home, or a basedir that contains the cwd's basedir. These paths can differ across machines.

#### Side effects

- Path normalization and the [preprocessed C/C++ input](#matching-local-and-remote-cc-inputs) affect sccache's cache key. Affected compiles can't reuse cache entries across builds with and without REAPI enabled.
- Panic messages and debug information may contain remapped paths.

#### Path normalization configuration

The initial implementation enables path normalization whenever REAPI is configured. There is no separate setting for it.

A separate setting could allow local-only builds and sccache-dist to use path normalization independently of REAPI, with normalized and unnormalized compiles keeping separate cache entries. This is left for future work, with the following questions open for discussion:
- Should users be able to disable path normalization when REAPI is enabled, even if local and remote compiles then produce different outputs?
- Should local-only builds also use the sysroot of symlinks that excludes rust-src, or should it remain specific to REAPI?

### Matching local and remote C/C++ inputs

With REAPI enabled on Linux clients, sccache compiles eligible C/C++ sources from their preprocessed form, even when compiling locally or falling back from remote execution. This ensures that local and remote compilers receive the same input. Both on the worker and locally, sccache compiles in a directory laid out like the worker's root and maps that directory to `.` with `-ffile-prefix-map`, so local and remote objects contain the same paths.

The REAPI executor requests this during compile preparation, and sccache accounts for it in the cache key.

### Embedded local paths and cache reuse

When a crate embeds a local path in its output, building it from a different location can change that output. Since other crates depend on it, the change can cause cache misses throughout the dependency graph.

Local paths can remain in outputs even with REAPI enabled:
- Crates without path normalization may retain paths to source files, Cargo's build dir or the rustup sysroot. This includes proc macros that specify their own `--sysroot` (see [Compiles without path normalization](#compiles-without-path-normalization)).
- Proc macros can embed local paths through expressions such as `env!("CARGO_MANIFEST_DIR")`, even when path normalization applies.
- Local fallbacks can embed client paths in place of worker paths. When sccache detects the worker's root in an output, it recompiles the crate locally (see [Detecting the worker's root in outputs](#detecting-the-workers-root-in-outputs)). The resulting output may contain the local source directory or the value of `OUT_DIR`.

Different crates can embed paths from different directories, so keeping the checkout path consistent isn't always enough:

| If a dependency embeds… | Builds may miss the cache when… |
|---|---|
| Its source directory within the workspace | The checkout path differs |
| Its source directory under cargo home | The cargo home path differs |
| Its build script's output directory (`OUT_DIR`) | The target dir differs |

For example, two CI runners build the same project at `/repo`, with cargo homes at `/home/alice/.cargo` and `/home/bob/.cargo`. A registry crate that uses `env!("CARGO_MANIFEST_DIR")` embeds a path under each runner's cargo home, so its output differs between the runners, and the crates that depend on it can miss the cache.

Cargo home defaults to `~/.cargo`, so its absolute path can vary across users. Setting it to a common location such as `/opt/cargo` allows machines to share cached results that would otherwise differ because of this path.

CI runners can avoid all three sources of cache misses by using consistent checkout, cargo home and target dir paths.

### Detecting the worker's root in outputs

A crate can embed an absolute path from the worker's filesystem through expressions such as `env!("CARGO_MANIFEST_DIR")`. For example, a crate compiled under `/worker/build/123` may embed `/worker/build/123/src` in its output. Downloading that output would leave the client with a path that refers to the worker's filesystem, so sccache must prevent the output from being used or cached as a successful compile.

#### Detection

sccache checks for the worker's root twice. The worker-side check prevents invalid results from entering the Action Cache as successful compiles. The client-side check protects against invalid results already in the Action Cache.

**On the worker:** after the compile, the worker command scans the outputs for its root. If it finds a match, it reports the action as failed, even if the compile succeeded.

The worker reports the rejection separately from compiler errors, so that sccache can distinguish the two. As with other failed actions, sccache treats a cached failure as a miss.

**On the client:** the worker reports its root as part of the action result. Since the Action Cache stores this information alongside the compiled outputs, sccache can check for worker paths both after remote execution and on cache hits. This also catches results produced by workers that skipped the scan.

If the worker's root is missing or malformed, sccache rejects the result because it can't reliably check the outputs for worker paths.

#### Fallback behavior

If either scan detects the worker's root, sccache recompiles the crate locally and remembers the action digest for the lifetime of the sccache daemon. Later misses for that digest compile locally, without an Action Cache lookup or remote execution. Actions with other digests remain eligible for remote execution.

Remote executions of the same action that are already in progress may still complete.

#### Limitations

Both scans search for the worker's root as a sequence of bytes. They can detect paths stored as plain bytes, but may miss paths encoded across byte boundaries in LLVM bitcode.

In a NativeLink experiment with `-C linker-plugin-lto`, a worker path in LLVM bitcode passed the client-side scan and appeared in the linked binary.

For this reason, compiles with `-C linker-plugin-lto` enabled stay local. [#3208](https://github.com/mozilla/sccache/pull/3208) addresses a similar problem for `OUT_DIR` in sccache's configured cache by searching bitcode at every bit offset.

### rustc non-determinism

Depending on the rustc version, compiler metadata can vary between builds or across host CPUs. As a result, compiling the same crate locally and remotely can produce different outputs. Affected crates remain eligible for remote execution.

Both sccache's cache key and the action digest depend on the compiled outputs of a crate's dependencies. If a dependency produces different outputs locally and remotely, crates that depend on it can miss both caches.

Known examples include [rust#159677](https://github.com/rust-lang/rust/issues/159677) and [rust#164379](https://github.com/rust-lang/rust/issues/164379).

## Performance

### When remote execution helps

Remote execution is most likely to benefit small CI runners and builds that share cached results across machines. On a fast local machine with idle CPUs, the overhead of remote execution may outweigh the benefits for small compiles (see [Scheduling local and remote compiles](#scheduling-local-and-remote-compiles)).

In dev builds, Cargo enables incremental compilation by default for workspace members and path dependencies. These compiles stay local, leaving only other dependencies eligible for remote execution. Release builds and builds with `CARGO_INCREMENTAL=0` can also run eligible workspace members and path dependencies remotely.

### Loss of pipelined compilation

During a local compile, Cargo can start compiling dependent crates as soon as rustc produces metadata (`.rmeta`), while code generation continues. sccache supports this ([#2875](https://github.com/mozilla/sccache/pull/2875)).

REAPI v2 makes all outputs available only after the action completes, which delays dependent compiles and can increase build times for long dependency chains. A separate metadata-only action wouldn't solve this, because Cargo needs the `.rmeta` produced by the full compile.

### Limits

- **Concurrency:** Cargo's `-j` limits the number of concurrent compiles, including remote ones. Increasing `-j` allows a build to use more of the farm's capacity.
- **Output downloads:** sccache has no build graph, so it downloads all outputs from every Action Cache hit and remote execution. It has no equivalent of Bazel's "build without the bytes".
- **Archive timestamps:** some tools embed timestamps when archiving C/C++ object files. Each time the build script recreates the archive, its contents can change, causing an Action Cache miss for the crate that bundles it.

## Acceptance criteria

### Compilation correctness

- Using a rustc version that produces deterministic output for the tested workload (see [rustc non-determinism](#rustc-non-determinism)), compare the outputs of local and remote compiles byte for byte for supported client/worker combinations, with REAPI enabled and the same compile preparation applied in both cases.
- Without REAPI configured, confirm sccache behaves as before.
- Confirm that an action built with sccache's existing file hashes has the same digest as one built by hashing every input, including a file large enough to go through ByteStream.
- With sccache-dist on the executor interface, confirm its existing tests pass and a distributed build behaves as before.
- Compile with two configurations of the same C compiler, such as two targets or two ABIs, in both orders: confirm that both run remotely and that their objects match local compiles.
- With a clang configuration file that only one target loads, confirm that compiles for that target run locally.
- With a clang whose name picks a target, such as `x86_64-linux-gnu-clang`, confirm that its compiles run locally, and that they run remotely when `--target` sets the target explicitly.

### Cache sharing and path normalization

- Build the same project from two checkout paths on the same machine, starting the second build with an empty configured cache. Confirm that eligible crates get Action Cache hits when neither they nor any of their dependencies embed a local path (see [Embedded local paths and cache reuse](#embedded-local-paths-and-cache-reuse)).
- With and without `SCCACHE_CACHE_PROC_MACROS=1`, confirm that:
    - proc macros compile locally, with path normalization where it applies;
    - eligible crates that use them run on the farm from Linux clients;
    - with proc macros that don't embed a path, those crates get Action Cache hits across checkouts with different cargo homes.
- With `SCCACHE_CACHE_PROC_MACROS=1`, also confirm that a proc macro's key changes with the normalization and with the linker.
- With `SCCACHE_BASEDIRS` set to each checkout's root, confirm that sccache's configured cache hits across two checkouts with REAPI configured, as it does without REAPI, including when each checkout has its own target dir outside both checkouts.
- With `SCCACHE_BASEDIRS=/checkout:/other`, build at `/checkout` with `--remap-path-prefix=/checkout=/virtual`, then change only the mapping to `/other=/virtual`: confirm a miss in sccache's configured cache, and that the first output names the checkout's files under `/virtual` and the second doesn't.
- Against a server that only caches, with results a farm wrote, confirm that lookups hit and misses compile locally.

### Failure handling and fallback

- Make the farm unavailable or let an RPC deadline expire: confirm the build completes locally and reports the fallback.
- Against a server without BLAKE3, confirm that compiles stay local and sccache reports why.
- Return a retry delay in `RetryInfo`: confirm that sccache waits for it, and that it compiles locally when the delay would exceed the deadline.
- Interrupt an execution stream: confirm that sccache reattaches and gets the result. Make `WaitExecution` return `NOT_FOUND`: confirm that sccache calls `Execute` again.
- Evict uploaded inputs from the CAS: confirm that sccache uploads them again and the execution succeeds.
- Change an input after sccache hashed it: confirm that the compile runs locally, the stale digest is discarded and the next compile of that input can run remotely.
- Let several actions exceed `queue_timeout_secs` while queued on the farm: confirm that remote execution pauses and Action Cache lookups continue.
- Let several compiles reach `queue_timeout_secs` while waiting for a remote slot: confirm that remote execution doesn't pause.
- Let several executions pass the execution deadline: confirm that remote execution pauses. Let several actions run out of time on workers: confirm that remote execution doesn't pause. Test each case with the failure in the worker check and in a compile.
- Refuse uploads or executions, then change the credentials: confirm that remote execution resumes.
- Make a remote C/C++ compile fail, then make the local compile from preprocessed source fail too: confirm that sccache compiles with the original compiler command and doesn't store the result in its configured cache.

### Scheduling and concurrency

- With `local_slots` set and a high `-j`, confirm that no more than `local_slots` compiles run locally at once, links included.
- Stop a CLI while it holds a local slot: confirm the daemon frees the slot.
- With one local slot, confirm that a linker that the slot-holding compile starts through sccache doesn't wait forever for the slot.
- With one local slot taken, confirm a miss that reaches `queue_timeout_secs` waits for the local slot.

### Security and result validation

- With `on_miss = "local"`, seed one hit and force one miss: confirm the build sends no upload, Action Cache write or execution request.
- Confirm that sccache distinguishes compiler errors from outputs rejected by the worker-root scan, and that a compiler error doesn't prevent later remote executions of the same action.
- Give sccache an Action Cache hit whose outputs contain its worker's root: confirm the compile runs locally and the result doesn't reach sccache's configured cache.
- Give sccache an Action Cache hit whose result doesn't report a worker root: confirm the same.
- After a worker-root refusal, confirm that a later miss of the same action compiles locally without an Action Cache lookup.
- On a worker image without a tool that can search binary files, confirm that sccache reports the missing requirement, keeps using Action Cache hits and compiles later misses locally.
- After a worker-root refusal, confirm that an action with another digest is still eligible for remote execution.
- Restart the sccache daemon after a worker-root refusal: confirm it no longer remembers the refusal.
- Build a binary with `lto = true` and `opt-level = 0` that prints a string a dependency gets from a proc macro reading `CARGO_MANIFEST_DIR` with `std::env::var`: confirm the dependency compiles locally with the linker-plugin LTO reason, sends no Action Cache lookup, and that the binary prints the client's path.

### Performance measurements

- Compare repeated cold and warm builds with local Cargo, including cache hits, remote execution, and fallback overhead, and measure how much the lost `.rmeta` pipelining of remote compiles costs.
- For a compile that misses in sccache's configured cache and hits in the Action Cache, measure three stages separately: computing sccache's key, building the action and hashing its inputs, and the Action Cache lookup. Measure action building with and without reusing sccache's file hashes.
- For the same compile, measure two elapsed times from receiving the compile request: until the checked outputs are at their local paths, and until sccache returns the result to the client. Both include CAS downloads and result checks. The second also includes preparing the cache entry and writing it to sccache's configured cache, such as S3.

## Implementation approach

The implementation is split into independently testable changes:
1. Introduce the executor interface while preserving local and sccache-dist behavior.
2. Support Action Cache lookups and local compilation on misses, including path normalization and result validation.
3. Add remote execution, toolchain uploads, worker checks and scheduling.
4. Extend platform support and authentication options.

Cache-key correctness issues that also affect builds without REAPI can be addressed independently.

Implementation progress and individual PRs are tracked in [#358](https://github.com/mozilla/sccache/issues/358).

## Potential future work

The following extensions are outside the initial scope and could be considered based on maintainer feedback and user needs:
- **Publishing local results:** allow clients to populate the Action Cache with locally compiled results. This would enable standalone cache servers such as bazel-remote ([#2278](https://github.com/mozilla/sccache/issues/2278)) and would require a policy for trust and compatibility with worker outputs.
- **macOS clients:** support remote compilation of crates that load proc macros and eligible C/C++ compiles.
- **Worker architectures:** investigate remote execution on workers with a different CPU architecture from the client (see [rustc non-determinism](#rustc-non-determinism)).
- **Preinstalled toolchains:** allow clients to use toolchains already installed on workers or available in the CAS, while ensuring that the action's key identifies the exact toolchain.
- **Digest functions:** SHA-256 for farms that don't support BLAKE3. Clients sharing Action Cache entries would need to use the same digest function.
- **Compiler errors:** allow users to return compiler errors from workers directly, without retrying locally.
