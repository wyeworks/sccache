# REAPI (experimental)

sccache can use a [Remote Execution API](https://github.com/bazelbuild/remote-apis) (REAPI) v2.1 server, such as Buildbarn or NativeLink, for Rust compiles and eligible C and C++ compiles from Cargo build scripts. A compile that misses sccache's cache is looked up in the server's action cache, and on a miss it runs on the server's workers, so that every client gets its result.

## Build

The `reapi` cargo feature isn't in the default features or in release binaries:

```sh
cargo install sccache --features reapi
```

## Configuration

`[reapi]` in the client config turns it on and disables client-side mode. Configure only one of REAPI and the sccache-dist scheduler (see [Configuration](Configuration.md) for settings). A minimal config:

```toml
[reapi]
endpoint = "grpcs://remote.example.com:443"
auth_token_file = "/home/user/.config/sccache/reapi-token"

[reapi.platform]
OSFamily = "linux"
```

The `platform` properties pick the workers, and the server's documentation lists the ones it matches on. Each action carries them and the `salt`, so clients with a different salt or platform don't share action cache entries. In a pool with workers of more than one CPU architecture, add the property that tells them apart, such as `Arch` or `ISA`: otherwise an arm64 client's actions can land on amd64 workers, fail there, and then compile locally at every miss.

Run `sccache --show-stats` after a build to see REAPI lookups, cache misses,
cache hits, worker executions, and local fallback reasons. These counts are
cumulative. A local sccache hit does not require a remote lookup. Cargo’s
incremental compilation can also bypass sccache. Use `CARGO_INCREMENTAL=0`
when testing which Rust compiles reach REAPI.

## What runs through REAPI

An rlib compile runs through REAPI when:

- it's run by rustc, not by a driver such as clippy-driver, and its `rustc -vV` prints a commit hash;
- the client doesn't run Windows;
- its sources and dependencies are under the cwd or Cargo’s target dir, and their paths contain no parent components;
- it has no `-C target-cpu=native`, `-Z tune-cpu=native`, PGO profile, `--remap-path-prefix`, custom target spec, or absolute path in a `-C` or `-Z` option other than the linker's;
- the environment inputs it tracks can be represented in the remote command;
- `SCCACHE_RECACHE` and `SCCACHE_NO_CACHE` are unset. With either, it compiles locally, without a lookup or an execution.

Other compiles run locally. `sccache --show-stats` counts the action cache hits and the executions, and lists, by reason, the compiles that ran locally.

## Lookups and execution

sccache connects to the server and hashes each toolchain's files again when they change. Recently modified toolchain files are given time to settle before hashing. The digests are kept in `<reapi.cache_dir>/reapi-digests.json`, so after a restart only changed files are hashed again. On a hit, sccache writes the compile's outputs and caches them as it would a local compile's.

On a miss, with `on_miss = "execute"` (the default), sccache uploads the compile's inputs and toolchain to the server's CAS and runs it on a worker, and the server caches the result. Execution needs a server that executes actions, and a Linux client or a Linux toolchain for the client's rustc (see below). With `on_miss = "local"`, a miss compiles locally and sccache never writes to the server.

If the action cache has a result but the CAS is missing one of its outputs, sccache follows the configured miss policy. When it can run the action remotely, it bypasses the stale entry. Successful reruns appear in both `REAPI executions` and `REAPI executions for missing outputs`. With `on_miss = "local"`, or if the new outputs are also missing, the compile runs locally.

Before a toolchain's first execution after sccache starts, sccache runs its `rustc -vV` on a worker. If the workers can't run it, for example on another CPU architecture, or it reports another commit hash than the local rustc, that toolchain's misses compile locally until sccache restarts, and its lookups continue. A check that fails to reach a worker runs again at the next miss.

A compile that can't run through REAPI, or fails on a worker, runs locally with the arguments a worker uses, so that its outputs match a worker's. It uses a copy of the Rust sysroot under `<reapi.cache_dir>/reapi-sysroot-copies`, which is never removed; a crash while making a copy can leave a `<name>.XXXX` directory there too. A compile that fails on a worker runs on a worker again, then locally, at every build. cargo's `--diagnostic-width` isn't sent, so that clients with different terminals share results; a replayed warning wraps at the width of the terminal that ran it first.

## Clients that don't run Linux

A client that doesn't run Linux, such as a Mac, takes the toolchain its workers run from a `[[dist.toolchains]]` entry of `type = "path_override"`, as sccache-dist does (see [DistributedQuickstart.md](DistributedQuickstart.md)):

- `compiler_executable` is the client's `<sysroot>/bin/rustc`, where `rustc --print sysroot` prints the sysroot;
- `archive` is a tar.gz of a Linux toolchain of the same rustc version, with the client's target added, such as `aarch64-apple-darwin`;
- `archive_compiler_executable` is its rustc, which must be a `<sysroot>/bin/rustc` path in the archive.

Other entry types are ignored, and of two entries for the same rustc, the first is used. sccache unpacks that sysroot, and nothing else, under `<reapi.cache_dir>/reapi-worker-toolchains` the first time a compile needs it, and again when the archive file changes, removing the earlier copy; compiles don't wait for that past `ready_wait_secs`. An archive with a symlink that resolves out of the sysroot, or nowhere, isn't used, and one that fails to unpack is tried again after a minute.

With it, that rustc's lookups and executions use the Linux toolchain, unless the archive's std for the compile's target has other file names or sizes than the local one, which means another rustc version: then those compiles run locally. A compile that loads a proc macro runs locally too, since a proc macro is a library for the client's OS. Without an entry, the client's lookups use its own toolchain, and its misses compile locally.

## Slots

`local_slots` is the most compiles sccache runs locally at once, C and C++ ones included, and also while the server can't be reached. A miss that could execute compiles locally while fewer run, so it never reaches the server's action cache: for other clients to get hits, keep `local_slots` below cargo's `-j`. A miss that finds no free local slot executes once one of `remote_slots` is free, or compiles locally if a local slot frees first, or after `queue_timeout_secs` without a free slot. Without `local_slots`, a miss executes whenever it can, and local compiles run as cargo starts them. Without `remote_slots`, executions aren't limited.

## C and C++ build scripts

Eligible C and C++ compiles from Cargo build scripts, such as those using the
`cc` crate, can run remotely. They must use GCC or Clang on a Linux client and
compile one source file to an object. The source and object must be under the
package directory or Cargo’s build directory. Standalone assembly, archiving,
and linking run locally.

GCC must be able to find `cc1`, `as`, and `cc1plus` for C++. Clang compiles that
load a config file stay local. The same applies to options the worker cannot
reproduce, such as `-march=native`, precompiled headers, coverage, and options
that read extra files or produce outputs other than an object and a depfile.

The client preprocesses the source and ships the compiler, its helper programs,
and their shared libraries. Workers need the same CPU architecture and a glibc
at least as new as the client's. Before executing compiles, sccache checks the
compiler's target, version, and helper programs on a worker.

On local fallback, sccache tries to produce the same object from the
preprocessed source. If that fails, it runs the original compiler command.
Archive tools that record timestamps can reduce remote cache hits for Rust
crates that bundle the resulting objects.

## Credentials

A `grpcs://` server's certificate must chain to one of the certificates in `tls_ca_file`, or, without it, to one of the system's root certificates. A server that asks for a client certificate gets the one in `tls_client_certificate_file`. Certificate name mismatch errors omit the endpoint hostname and names listed in the certificate. With `grpc://`, the credentials and everything else travel in plain text.

Each call carries the token in `auth_token_file` and the headers in `[reapi.headers]`, whose values sccache leaves out of logs and errors. A syntax error in the config file can still print the line it's on, so keep secrets in `auth_token_file` or a credential helper rather than in `[reapi.headers]`. sccache reads `auth_token_file` again every 10 seconds at most, and uses the token there if it changed, so a job can replace a short-lived token. The job should write the new token to another file and rename it over `auth_token_file`, so that sccache never reads half a token.

Instead of `auth_token_file`, `credential_helper` can name a [Bazel credential helper](https://github.com/EngFlow/credential-helper-spec), as an absolute path or a name on the sccache server's `PATH`. Before connecting, sccache runs `<helper> get` for each gRPC service it calls and writes `{"uri": "https://<host>[:<port>]/<service>"}` to its stdin. sccache sends the headers the helper prints for a service with each call to that service, in place of configured headers of the same name. At the next compile, sccache runs the helper again for a service:

- from a minute before its `expires`, but not within 10 seconds of the last run;
- after its `expires`, or 30 minutes after a run that printed no `expires`;
- after the server refuses its headers.

A compile that starts after the headers expired waits for that run, usually up to 10 seconds, the helper's timeout. The compile's later calls don't wait again.

A helper that fails or takes more than 10 seconds when sccache has connected leaves the headers it printed before in use, and runs again in the background 10 seconds later at the earliest. Until then, compiles don't wait for it. When it fails as sccache connects, compiles run locally, and sccache tries again as after a failed connection. Its stderr is discarded, so run `<helper> get` by hand to see why it fails. `SCCACHE_LOG=debug` logs each run. The helper runs with the environment and working directory of the sccache server, which come from the build that started the server. A helper that reads files relative to Bazel's workspace needs absolute paths here.

The URIs are the ones Bazel sends, so a helper written for Bazel gets the URIs it expects: they start with `https`, for a `grpc://` endpoint too, leave out port 443, and end with one of `build.bazel.remote.execution.v2.ActionCache`, `build.bazel.remote.execution.v2.Capabilities`, `build.bazel.remote.execution.v2.ContentAddressableStorage`, `build.bazel.remote.execution.v2.Execution` and `google.bytestream.ByteStream`. A helper that expects other URIs can be wrapped in a script that rewrites `uri` before passing the request on. Bazel sends a header whose name ends in `-bin` as binary. sccache sends only text headers, so a helper that prints one fails.

Each call carries a `RequestMetadata` with sccache's name and version and an ID for the sccache server's run, and lookups and executions also carry the action's digest, so the server's logs can tell sccache's calls apart.

## Failures and retries

- An action cache lookup, an upload, or the start of a download that the server answers within a second with UNAVAILABLE or RESOURCE_EXHAUSTED is tried twice more, after 200 and 400 ms.
- A failed connection is retried after 5 to 60 seconds, and a failed hashing of a toolchain after a minute.
- After 3 action cache lookups fail in a row, compiles skip the lookup for 5 seconds, doubling up to 60 while lookups keep failing. Executions pause the same way, and misses compile locally meanwhile.
- A miss that the server reports queued for longer than `queue_timeout_secs` (60 by default) compiles locally, and counts as a failed execution toward the pause.
- Each action has a 9-minute timeout. An action that runs out of time compiles locally and doesn't count toward the pause, and sccache stops waiting for an execution after 10 minutes.
- A server older than REAPI v2.1 isn't used until sccache restarts.
- A server that refuses the credentials when sccache connects isn't used until sccache restarts or the credentials change: a new auth token, or new headers from the credential helper. A server that refuses them later, with UNAUTHENTICATED, or with PERMISSION_DENIED to a lookup or a download, is connected to again, and if it refuses them again, the same applies.
- After PERMISSION_DENIED on an upload or execution, sccache continues to use the action cache and compiles misses locally until the credentials change or sccache restarts.
- If an input changes between hashing and upload, sccache compiles locally and hashes the input again on the next compile.
- A toolchain without rustc or std isn't used until it changes. A rustc whose `rustc -vV` prints `commit-hash: unknown` always compiles locally.

## Limits

- sccache downloads a result's stdout or stderr up to 8 MiB, an output file up to 4 GiB, and a server's answer with a result up to 32 MiB. A compile whose result is larger runs locally.
- The compile's stdout and stderr from the server lose any terminal control sequence except colors, so a server can't set the terminal's title or clipboard, or rewrite what it shows. Worker paths in them are replaced with local ones, but a local path with a `"` or `\` isn't escaped again in JSON diagnostics.
- A proc macro that reads env vars or files that rustc doesn't record in the dep-info gets the worker's, not the client's, and they aren't part of the action's key.
- Rust source paths can step out of directories with `..` within the same input root mapping. Paths that step out of a symlink or across mapped roots compile locally.

## Trust

Clients never write to the action cache: only the server does, from its workers' results. Anyone who can write to the server's action cache or CAS, run its workers, or, with `grpc://`, read and change the traffic, can put code into every client's rlibs and the binaries linked from them. Use `grpcs://` and a server whose action cache only its workers write to.
