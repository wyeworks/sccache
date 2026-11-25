//! System tests for compiling Rust code with cargo.
//!
//! Any copyright is dedicated to the Public Domain.
//! http://creativecommons.org/publicdomain/zero/1.0/

pub mod helpers;

#[cfg(all(feature = "reapi", unix))]
#[path = "helpers/reapi.rs"]
mod reapi_test;

use anyhow::{Context, Result, bail};
use helpers::{CARGO, cargo_clean, copy_test_crate, sccache_command, stop_sccache};

use assert_cmd::prelude::*;
use fs_err as fs;
use helpers::SccacheTest;
use predicates::prelude::*;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

#[macro_use]
extern crate log;

#[test]
fn test_rust_cargo_check() -> Result<()> {
    test_rust_cargo_cmd("check", SccacheTest::new(None)?)
}

#[test]
fn test_rust_cargo_check_readonly() -> Result<()> {
    test_rust_cargo_cmd_readonly("check", SccacheTest::new(None)?)
}

#[test]
fn test_rust_cargo_build() -> Result<()> {
    test_rust_cargo_cmd("build", SccacheTest::new(None)?)
}

#[cfg(all(feature = "reapi", unix))]
#[test]
fn test_reapi_remote_hit_and_local_fallback() -> Result<()> {
    use reapi_test::ReapiTestServer;
    use sccache::config::{FileConfig, ReapiConfig};
    use std::sync::Arc;

    let mut test_info = SccacheTest::new(None)?;
    let runtime = tokio::runtime::Runtime::new()?;
    let farm = Arc::new(ReapiTestServer::default());
    let endpoint = runtime.block_on(farm.serve());
    let checkout = test_info.tempdir.path().join("project");
    fs::create_dir_all(checkout.join("src"))?;
    // Match Cargo's physical cwd, including macOS's /var -> /private/var alias.
    let checkout = checkout.canonicalize()?;
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname = \"reapi_smoke\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )?;
    fs::write(
        checkout.join("src/lib.rs"),
        "pub fn strings() -> Vec<String> { vec![format!(\"{}\", 1)] }\n\
         include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n",
    )?;
    // Give the crate its own OUT_DIR instead of inheriting sccache's build-script directory.
    fs::write(
        checkout.join("build.rs"),
        r#"
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("generated.rs"), "pub fn generated_source() -> &'static str { file!() }").unwrap();
}
"#,
    )?;
    let reapi_cache = test_info.tempdir.path().join("reapi-cache");
    let token_file = test_info.tempdir.path().join("token");
    fs::write(&token_file, "  test-token\n")?;
    let mut config = FileConfig {
        reapi: Some(ReapiConfig {
            endpoint,
            cache_dir: reapi_cache.clone(),
            instance_name: "smoke".into(),
            auth_token_file: Some(token_file),
            ready_wait_secs: 120,
            salt: String::new(),
            platform: Default::default(),
            ..Default::default()
        }),
        client_side_mode: true,
        ..Default::default()
    };
    // REAPI preparation must use its own cache, even if dist.cache_dir is unusable.
    config.dist.cache_dir = test_info.tempdir.path().join("unusable-dist-cache");
    fs::write(&config.dist.cache_dir, "not a directory")?;
    let config_path = test_info.tempdir.path().join("reapi.toml");
    fs::write(&config_path, toml::to_string(&config)?)?;
    test_info
        .env
        .push(("SCCACHE_CONF", config_path.as_os_str().to_owned()));
    test_info.env.push(("SCCACHE_CLIENT_SIDE", "true".into()));
    restart_sccache(
        &test_info,
        Some(vec![
            ("SCCACHE_CONF".into(), config_path.to_str().unwrap().into()),
            ("SCCACHE_CLIENT_SIDE".into(), "true".into()),
        ]),
    )?;
    let output = test_info.show_stats()?;
    let stats: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)?;
    assert_eq!(stats["stats"]["reapi"]["action_cache_lookups"], 0);
    assert_eq!(stats["stats"]["reapi"]["action_cache_misses"], 0);
    test_info
        .show_text_stats(false)?
        .try_stdout(predicate::str::contains("REAPI action cache lookups"))?;

    let target = cargo_build(&test_info, &checkout)?;
    let original = fs::read(target.join("debug/libreapi_smoke.rlib"))?;
    assert!(reapi_cache.join("reapi-sysroot-copies").is_dir());
    let absolute_checkout = checkout.canonicalize()?;
    assert!(
        memchr::memmem::find(&original, absolute_checkout.as_os_str().as_encoded_bytes()).is_none()
    );
    let stats = test_info.show_stats()?;
    let stats: serde_json::Value = serde_json::from_slice(&stats.get_output().stdout)?;
    assert_eq!(stats["stats"]["cache_misses"]["counts"]["Rust"], 1);
    assert_eq!(stats["stats"]["reapi"]["action_cache_lookups"], 1);
    assert_eq!(stats["stats"]["reapi"]["action_cache_misses"], 1);
    assert_eq!(
        stats["stats"]["reapi"]["local_compilations"]["not in the action cache"],
        1
    );
    let action = {
        let requests = farm.lookup_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        requests[0].action_digest.clone().unwrap()
    };
    let outputs = fs::read_dir(target.join("debug/deps"))?
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name()?.to_str()?;
            if name.starts_with("libreapi_smoke-")
                && matches!(path.extension()?.to_str()?, "rlib" | "rmeta")
            {
                Some((
                    format!(".sccache-build/debug/deps/{name}"),
                    fs::read(&path).unwrap(),
                ))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), 2);
    farm.cache_outputs(action.clone(), outputs);

    // Keep REAPI's digest cache but give the daemon an empty local result cache.
    let local_cache = test_info.tempdir.path().join("remote-hit-cache");
    for (name, value) in &mut test_info.env {
        if *name == "SCCACHE_DIR" {
            *value = local_cache.as_os_str().to_owned();
        }
    }
    restart_sccache(
        &test_info,
        Some(vec![
            ("SCCACHE_CONF".into(), config_path.to_str().unwrap().into()),
            ("SCCACHE_DIR".into(), local_cache.to_str().unwrap().into()),
        ]),
    )?;
    fs::remove_dir_all(&target)?;
    cargo_build(&test_info, &checkout)?;
    assert_eq!(
        original,
        fs::read(target.join("debug/libreapi_smoke.rlib"))?
    );
    let stats = test_info.show_stats()?;
    let stats: serde_json::Value = serde_json::from_slice(&stats.get_output().stdout)?;
    assert_eq!(stats["stats"]["reapi"]["action_cache_hits"], 1);
    assert_eq!(stats["stats"]["reapi"]["action_cache_lookups"], 1);
    assert_eq!(stats["stats"]["reapi"]["action_cache_misses"], 0);
    assert_eq!(farm.lookup_requests.lock().unwrap().len(), 2);
    assert_eq!(farm.read_requests.lock().unwrap().len(), 2);
    assert_eq!(
        farm.lookup_requests.lock().unwrap()[1]
            .action_digest
            .as_ref(),
        Some(&action)
    );
    fs::remove_dir_all(&target)?;
    cargo_build(&test_info, &checkout)?;
    test_info
        .show_stats()?
        .try_stdout(predicate::str::contains(
            r#""cache_hits":{"counts":{"Rust":1},"adv_counts":{"rust":1}}"#,
        ))?;

    assert_eq!(farm.lookup_requests.lock().unwrap().len(), 2);
    assert_eq!(farm.read_requests.lock().unwrap().len(), 2);

    Command::new(CARGO.as_os_str())
        .args(["build", "--offline"])
        .arg("--target-dir")
        .arg(&target)
        .envs(test_info.env.iter().cloned())
        .env("RUSTFLAGS", "--remap-path-prefix=/unused=/unused")
        .current_dir(&checkout)
        .assert()
        .try_success()?;
    let stats = test_info.show_stats()?;
    let stats: serde_json::Value = serde_json::from_slice(&stats.get_output().stdout)?;
    assert_eq!(
        stats["stats"]["reapi"]["local_compilations"]["--remap-path-prefix"],
        1
    );
    test_info
        .show_text_stats(false)?
        .try_stdout(predicate::str::contains("REAPI local compilations:"))?;
    assert_eq!(
        *farm.capabilities_requests.lock().unwrap(),
        vec![("smoke".to_owned(), Some("Bearer test-token".to_owned())); 2]
    );
    Command::new(helpers::SCCACHE_BIN.as_os_str())
        .arg("--zero-stats")
        .envs(test_info.env.iter().cloned())
        .assert()
        .try_success()?;
    let output = test_info.show_stats()?;
    let stats: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)?;
    assert_eq!(stats["stats"]["reapi"]["action_cache_lookups"], 0);
    assert_eq!(stats["stats"]["reapi"]["action_cache_misses"], 0);
    assert_eq!(stats["stats"]["reapi"]["action_cache_hits"], 0);
    Ok(())
}

#[test]
fn test_rust_cargo_build_readonly() -> Result<()> {
    test_rust_cargo_cmd_readonly("build", SccacheTest::new(None)?)
}

#[test]
#[cfg(unix)]
fn test_run_log_no_perm() -> Result<()> {
    trace!("sccache with log");
    stop_sccache()?;
    let mut cmd = sccache_command();
    cmd.arg("gcc")
        .env("SCCACHE_ERROR_LOG", "/no-perm.log") // Should not work
        .env("SCCACHE_LOG", "debug");

    cmd.assert().failure().stderr(predicate::str::contains(
        "Cannot open/write log file '/no-perm.log'",
    ));
    Ok(())
}

#[test]
fn test_run_log() -> Result<()> {
    trace!("sccache with log");
    stop_sccache()?;

    let tempdir = tempfile::Builder::new()
        .prefix("sccache_test_rust_cargo")
        .tempdir()
        .context("Failed to create tempdir")?;
    let tmppath = tempdir.path().join("perm.log");
    let mut cmd = sccache_command();
    cmd.arg("--start-server")
        .env("SCCACHE_ERROR_LOG", &tmppath) // Should not work
        .env("SCCACHE_LOG", "debug");

    cmd.assert().success();
    stop_sccache()?;
    assert!(Path::new(&tmppath).is_file());
    Ok(())
}

/// This test checks that changing an environment variable reference by env! is detected by
/// sccache, causes a rebuild and is correctly printed to stdout.
#[test]
fn test_rust_cargo_run_with_env_dep_parsing() -> Result<()> {
    test_rust_cargo_env_dep(SccacheTest::new(None)?)
}

#[cfg(feature = "unstable")]
#[test]
fn test_rust_cargo_check_nightly() -> Result<()> {
    use std::ffi::OsString;

    test_rust_cargo_cmd(
        "check",
        SccacheTest::new(Some(&[(
            "RUSTFLAGS",
            OsString::from("-Cprofile-generate=."),
        )]))?,
    )
}

#[cfg(feature = "unstable")]
#[test]
fn test_rust_cargo_check_nightly_readonly() -> Result<()> {
    use std::ffi::OsString;

    test_rust_cargo_cmd_readonly(
        "check",
        SccacheTest::new(Some(&[(
            "RUSTFLAGS",
            OsString::from("-Cprofile-generate=."),
        )]))?,
    )
}

#[cfg(feature = "unstable")]
#[test]
fn test_rust_cargo_build_nightly() -> Result<()> {
    use std::ffi::OsString;

    test_rust_cargo_cmd(
        "build",
        SccacheTest::new(Some(&[(
            "RUSTFLAGS",
            OsString::from("-Cprofile-generate=."),
        )]))?,
    )
}

#[cfg(feature = "unstable")]
#[test]
fn test_rust_cargo_build_nightly_readonly() -> Result<()> {
    use std::ffi::OsString;

    test_rust_cargo_cmd_readonly(
        "build",
        SccacheTest::new(Some(&[(
            "RUSTFLAGS",
            OsString::from("-Cprofile-generate=."),
        )]))?,
    )
}

/// Test that building a simple Rust crate with cargo using sccache results in a cache hit
/// when built a second time and a cache miss, when the environment variable referenced via
/// env! is changed.
fn test_rust_cargo_cmd(cmd: &str, test_info: SccacheTest) -> Result<()> {
    // `cargo clean` first, just to be sure there's no leftover build objects.
    cargo_clean(&test_info)?;

    // Now build the crate with cargo.
    Command::new(CARGO.as_os_str())
        .args([cmd, "--color=never"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8().not())?
        .try_success()?;
    // Clean it so we can build it again.
    cargo_clean(&test_info)?;
    Command::new(CARGO.as_os_str())
        .args([cmd, "--color=always"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8())?
        .try_success()?;

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;

    Ok(())
}

fn restart_sccache(
    test_info: &SccacheTest,
    additional_envs: Option<Vec<(String, String)>>,
) -> Result<()> {
    let cache_dir = test_info.tempdir.path().join("cache");

    stop_sccache()?;

    trace!("sccache --start-server");

    let mut cmd = sccache_command();
    cmd.arg("--start-server");
    cmd.env("SCCACHE_DIR", &cache_dir);

    if let Some(additional_envs) = additional_envs {
        cmd.envs(additional_envs);
    }

    cmd.assert()
        .try_success()
        .context("Failed to start sccache server")?;

    Ok(())
}

/// Test that building a simple Rust crate with cargo using sccache results in the following behaviors (for three different runs):
/// - In read-only mode, a cache miss.
/// - In read-write mode, a cache miss.
/// - In read-only mode, a cache hit.
///
/// The environment variable for read/write mode is added by this function.
fn test_rust_cargo_cmd_readonly(cmd: &str, test_info: SccacheTest) -> Result<()> {
    // `cargo clean` first, just to be sure there's no leftover build objects.
    cargo_clean(&test_info)?;

    // The cache must be put into read-only mode, and that can only be configured
    // when the server starts up, so we need to restart it.
    restart_sccache(
        &test_info,
        Some(vec![("SCCACHE_LOCAL_RW_MODE".into(), "READ_ONLY".into())]),
    )?;

    // Now build the crate with cargo.
    Command::new(CARGO.as_os_str())
        .args([cmd, "--color=never"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8().not())?
        .try_success()?;

    // Stats reset on server restart, so this needs to be run for each build.
    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(r#""cache_hits":{"counts":{},"adv_counts":{}}"#).from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(
                r#""cache_misses":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;

    cargo_clean(&test_info)?;
    restart_sccache(
        &test_info,
        Some(vec![("SCCACHE_LOCAL_RW_MODE".into(), "READ_WRITE".into())]),
    )?;
    Command::new(CARGO.as_os_str())
        .args([cmd, "--color=always"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8())?
        .try_success()?;

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(r#""cache_hits":{"counts":{},"adv_counts":{}}"#).from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(
                r#""cache_misses":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;

    cargo_clean(&test_info)?;
    restart_sccache(
        &test_info,
        Some(vec![("SCCACHE_LOCAL_RW_MODE".into(), "READ_ONLY".into())]),
    )?;
    Command::new(CARGO.as_os_str())
        .args([cmd, "--color=always"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8())?
        .try_success()?;

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(r#""cache_misses":{"counts":{},"adv_counts":{}}"#)
                .from_utf8(),
        )?
        .try_success()?;

    Ok(())
}

fn test_rust_cargo_env_dep(test_info: SccacheTest) -> Result<()> {
    cargo_clean(&test_info)?;
    // Now build the crate with cargo.
    Command::new(CARGO.as_os_str())
        .args(["run", "--color=never"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8().not())?
        .try_stdout(predicates::str::contains("Env var: 1"))?
        .try_success()?;
    // Clean it so we can build it again.
    cargo_clean(&test_info)?;

    Command::new(CARGO.as_os_str())
        .args(["run", "--color=always"])
        .envs(test_info.env.iter().cloned())
        .env("TEST_ENV_VAR", "OTHER_VALUE")
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8())?
        .try_stdout(predicates::str::contains("Env var: OTHER_VALUE"))?
        .try_success()?;

    // Now get the stats and ensure that we had one cache hit for the second build.
    // The test crate has one dependency (itoa) so there are two separate compilations, but only
    // itoa should be cached (due to the changed environment variable).
    test_info
        .show_stats()?
        .try_stdout(predicates::str::contains(r#""cache_hits":{"counts":{"Rust":1}"#).from_utf8())?
        .try_success()?;

    drop(test_info);
    Ok(())
}

/// Test that building a simple Rust crate with cargo using sccache in read-only mode with an empty cache results in
/// a cache miss that is produced by the readonly storage wrapper (and does not attempt to write to the underlying cache).
#[test]
fn test_rust_cargo_cmd_readonly_preemtive_block() -> Result<()> {
    let test_info = SccacheTest::new(None)?;
    // `cargo clean` first, just to be sure there's no leftover build objects.
    cargo_clean(&test_info)?;

    let sccache_log = test_info.tempdir.path().join("sccache.log");

    stop_sccache()?;

    restart_sccache(
        &test_info,
        Some(vec![
            ("SCCACHE_LOCAL_RW_MODE".into(), "READ_ONLY".into()),
            ("SCCACHE_LOG".into(), "trace".into()),
            (
                "SCCACHE_ERROR_LOG".into(),
                sccache_log.to_str().unwrap().into(),
            ),
        ]),
    )?;

    // Now build the crate with cargo.
    // Assert that our cache miss is due to the readonly storage wrapper, not due to the underlying disk cache.
    Command::new(CARGO.as_os_str())
        .args(["build", "--color=never"])
        .envs(test_info.env.iter().cloned())
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("\x1b[").from_utf8().not())?
        .try_success()?;

    let log_contents = fs::read_to_string(sccache_log)?;
    assert!(
        predicates::str::contains("server has setup with ReadOnly").eval(log_contents.as_str())
    );
    assert!(
        predicates::str::contains("Error executing cache write: Cannot write to read-only storage")
            .eval(log_contents.as_str())
    );
    assert!(
        predicates::str::contains("DiskCache::finish_put")
            .not()
            .eval(log_contents.as_str())
    );

    // Stats reset on server restart, so this needs to be run for each build.
    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(r#""cache_hits":{"counts":{},"adv_counts":{}}"#).from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(
                r#""cache_misses":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;
    Ok(())
}

/// Copy the test crate to `name` under the test tempdir
/// and build it there with its own target directory.
///
/// Returns the checkout's target directory.
fn build_checkout(test_info: &SccacheTest, name: &str) -> Result<PathBuf> {
    let checkout = copy_test_crate(test_info.tempdir.path(), name)?;
    cargo_build(test_info, &checkout)
}

/// Build the crate in `checkout` with its own target directory.
///
/// Returns the checkout's target directory.
fn cargo_build(test_info: &SccacheTest, checkout: &Path) -> Result<PathBuf> {
    cargo_build_with_env(test_info, checkout, &[])
}

fn cargo_build_with_env(
    test_info: &SccacheTest,
    checkout: &Path,
    env: &[(&str, &OsStr)],
) -> Result<PathBuf> {
    let target_dir = checkout.join("target");
    Command::new(CARGO.as_os_str())
        // `--target-dir` rather than `CARGO_TARGET_DIR`,
        // since cargo forwards `CARGO_*` to rustc and sccache hashes them.
        .args(["build", "--color=never", "--target-dir"])
        .arg(&target_dir)
        .envs(test_info.env.iter().cloned())
        .env("CARGO_BUILD_BUILD_DIR", &target_dir)
        .envs(env.iter().copied())
        .current_dir(checkout)
        .assert()
        .try_success()?;
    Ok(target_dir)
}

/// Read the dep-info file cargo keeps for the crate `name` under `target_dir`.
fn read_dep_info(target_dir: &Path, name: &str) -> Result<String> {
    /// Search rather than assume `target/debug/deps`,
    /// since cargo changed the build-dir layout in rust-lang/cargo#15010.
    fn collect(dir: &Path, prefix: &str, found: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                collect(&path, prefix, found)?;
            } else if path.extension().is_some_and(|e| e == "d")
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(prefix))
            {
                found.push(path);
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    collect(target_dir, &format!("{name}-"), &mut found)?;
    found.sort();

    // One profile and no `--target`, so the crate is built exactly once.
    match found.as_slice() {
        [dep_info] => Ok(fs::read_to_string(dep_info)?),
        [] => bail!("no {name} dep-info file under {}", target_dir.display()),
        _ => bail!(
            "several {name} dep-info files under {}: {found:?}",
            target_dir.display()
        ),
    }
}

/// The same dependency built from two checkouts, the second one being a cache hit.
/// Whose paths does the second checkout's dep-info name? (mozilla/sccache#984)
#[test]
fn test_rust_cargo_dep_info_from_other_checkout() -> Result<()> {
    let test_info = SccacheTest::new(None)?;

    let target_a = build_checkout(&test_info, "a")?;
    let target_b = build_checkout(&test_info, "b")?;

    // Only `itoa` is shared;
    // the crate's own lib and bin are keyed on their differing cwd.
    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":1},"adv_counts":{"rust":1}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;

    let dep_info = read_dep_info(&target_b, "itoa")?;
    assert!(
        !dep_info.contains(target_a.to_str().unwrap()),
        "dep-info names checkout a:\n{dep_info}"
    );
    assert!(
        dep_info.contains(target_b.to_str().unwrap()),
        "dep-info does not name checkout b:\n{dep_info}"
    );
    Ok(())
}

/// Write a crate to `checkout` whose path dependency includes build script output,
/// so the checkout's path reaches both crates' keys through the cwd,
/// `CARGO_MANIFEST_DIR` and the dependency's `OUT_DIR` env-dep.
fn write_out_dir_crate(checkout: &Path) -> Result<()> {
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    fs::create_dir_all(checkout.join("src"))?;
    fs::create_dir_all(checkout.join("dep/src"))?;
    fs::write(
        checkout.join("Cargo.toml"),
        package("out-dir-test") + "\n[dependencies]\ndep = { path = \"dep\" }\n",
    )?;
    fs::write(
        checkout.join("src/lib.rs"),
        "pub fn answer() -> u32 { dep::ANSWER }\n",
    )?;
    fs::write(checkout.join("dep/Cargo.toml"), package("dep"))?;
    fs::write(
        checkout.join("dep/build.rs"),
        r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("answer.rs"), "pub const ANSWER: u32 = 42;").unwrap();
}
"#,
    )?;
    fs::write(
        checkout.join("dep/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/answer.rs\"));\n",
    )?;
    Ok(())
}

/// The test's tempdir by its real path, which is how cargo names it in `CARGO_MANIFEST_DIR`
/// and `[env]` paths; on macOS the tempdir is under a symlink to /private.
fn real_tempdir(test_info: &SccacheTest) -> Result<PathBuf> {
    let path = test_info.tempdir.path();
    if cfg!(unix) {
        Ok(fs::canonicalize(path)?)
    } else {
        Ok(path.to_owned())
    }
}

/// A crate and its path dependency, built from two checkouts listed in `SCCACHE_BASEDIRS`,
/// hit in the second one, whose dep-info still names its own files.
#[test]
fn test_rust_cargo_basedirs_other_checkout() -> Result<()> {
    let test_info = SccacheTest::new(None)?;
    let tempdir = real_tempdir(&test_info)?;
    let [a, b] = ["a", "b"].map(|name| tempdir.join(name));
    let basedirs = std::env::join_paths([&a, &b])?.into_string().unwrap();
    restart_sccache(
        &test_info,
        Some(vec![("SCCACHE_BASEDIRS".into(), basedirs)]),
    )?;

    write_out_dir_crate(&a)?;
    cargo_build(&test_info, &a)?;
    sccache_command()
        .arg("--zero-stats")
        .assert()
        .try_success()?;
    write_out_dir_crate(&b)?;
    let target_b = cargo_build(&test_info, &b)?;

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(r#""cache_misses":{"counts":{},"adv_counts":{}}"#)
                .from_utf8(),
        )?
        .try_success()?;

    let dep_info = read_dep_info(&target_b, "dep")?;
    assert!(
        !dep_info.contains(a.to_str().unwrap()),
        "dep-info names checkout a:\n{dep_info}"
    );
    assert!(
        dep_info.contains(b.to_str().unwrap()),
        "dep-info does not name checkout b:\n{dep_info}"
    );

    Ok(())
}

/// `SCCACHE_BASEDIRS` set for each build rather than for the server: each checkout
/// names only its own root and the second one still hits.
#[test]
fn test_rust_cargo_basedirs_from_compile_env() -> Result<()> {
    let test_info = SccacheTest::new(None)?;
    let tempdir = real_tempdir(&test_info)?;
    let [a, b] = ["a", "b"].map(|name| tempdir.join(name));
    restart_sccache(&test_info, None)?;

    write_out_dir_crate(&a)?;
    cargo_build_with_env(&test_info, &a, &[("SCCACHE_BASEDIRS", a.as_os_str())])?;
    sccache_command()
        .arg("--zero-stats")
        .assert()
        .try_success()?;
    write_out_dir_crate(&b)?;
    cargo_build_with_env(&test_info, &b, &[("SCCACHE_BASEDIRS", b.as_os_str())])?;

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(r#""cache_misses":{"counts":{},"adv_counts":{}}"#)
                .from_utf8(),
        )?
        .try_success()?;

    Ok(())
}

/// Test that without `SCCACHE_ALLOW_INCREMENTAL`, enabling cargo's incremental
/// compilation still makes sccache refuse to run.
#[test]
fn test_rust_cargo_incremental_refused_by_default() -> Result<()> {
    let test_info = SccacheTest::new(None)?;
    // Clean before setting the env var below: the refusal fires on any rustc
    // invocation, including the `rustc -vV` probe `cargo clean` makes.
    cargo_clean(&test_info)?;

    Command::new(CARGO.as_os_str())
        .args(["build", "--color=never"])
        .envs(test_info.env.iter().cloned())
        .env("CARGO_INCREMENTAL", "1")
        // Explicitly off, so the default is still tested on a machine that opted
        // in globally (`.env_remove` cannot undo cargo's `[env]` table).
        .env("SCCACHE_ALLOW_INCREMENTAL", "0")
        .current_dir(&test_info.crate_dir)
        .assert()
        .try_stderr(predicates::str::contains("incremental compilation is prohibited").from_utf8())?
        .try_failure()?;

    Ok(())
}

/// Builds with `CARGO_INCREMENTAL=1` twice, each from a clean target, and returns whether
/// rustc left an incremental session for the workspace lib after each build.
fn build_incremental_twice(test_info: &SccacheTest, allow: &str) -> Result<[bool; 2]> {
    let incremental_dir = test_info.tempdir.path().join("cargo/debug/incremental");
    let mut sessions = [false; 2];
    for session in &mut sessions {
        cargo_clean(test_info)?;
        Command::new(CARGO.as_os_str())
            .args(["build", "--color=never"])
            .envs(test_info.env.iter().cloned())
            .env("CARGO_INCREMENTAL", "1")
            .env("SCCACHE_ALLOW_INCREMENTAL", allow)
            .current_dir(&test_info.crate_dir)
            .assert()
            .try_success()?;
        *session = std::fs::read_dir(&incremental_dir).is_ok_and(|dir| {
            dir.filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().starts_with("mylib"))
        });
    }
    Ok(sessions)
}

/// Test that with `SCCACHE_ALLOW_INCREMENTAL` an incremental build succeeds and
/// splits per invocation: the workspace crates cargo hands `-C incremental=`
/// bypass the cache, while its registry dependencies keep hitting it.
#[test]
fn test_rust_cargo_incremental_allowed_deps_cached() -> Result<()> {
    let test_info = SccacheTest::new(None)?;

    // The workspace lib really went through rustc's incremental machinery.
    assert_eq!(build_incremental_twice(&test_info, "1")?, [true, true]);

    test_info
        .show_stats()?
        // itoa: one miss (first build), one hit (second build).
        .try_stdout(predicates::str::contains(r#""cache_hits":{"counts":{"Rust":1}"#).from_utf8())?
        .try_stdout(
            predicates::str::contains(
                r#""cache_misses":{"counts":{"Rust":1},"adv_counts":{"rust":1}}"#,
            )
            .from_utf8(),
        )?
        // The workspace lib bypassed the cache in both builds. `mybin` is rejected
        // on `--crate-type bin` first, which cargo passes ahead of the flag.
        .try_stdout(predicates::str::contains(r#""incremental":2"#).from_utf8())?
        .try_success()?;

    Ok(())
}

/// Test that with `SCCACHE_ALLOW_INCREMENTAL=cache` the workspace crates cargo hands
/// `-C incremental=` are cached too.
#[test]
fn test_rust_cargo_incremental_cached() -> Result<()> {
    let test_info = SccacheTest::new(None)?;

    // Only the first build ran rustc on the workspace lib; the second hit the cache.
    assert_eq!(build_incremental_twice(&test_info, "cache")?, [true, false]);

    test_info
        .show_stats()?
        // itoa and mylib: a miss each in the first build, a hit each in the second.
        .try_stdout(predicates::str::contains(r#""cache_hits":{"counts":{"Rust":2}"#).from_utf8())?
        .try_stdout(
            predicates::str::contains(
                r#""cache_misses":{"counts":{"Rust":2},"adv_counts":{"rust":2}}"#,
            )
            .from_utf8(),
        )?
        .try_stdout(
            predicates::str::contains(r#""incremental":"#)
                .not()
                .from_utf8(),
        )?
        .try_success()?;

    Ok(())
}

/// Test that a crate using a proc-macro hits the cache when the proc-macro was built into a
/// different target directory. On macOS the linker writes the proc-macro dylib's own path into
/// it, so hashing the whole file gave every target directory its own key.
#[test]
fn test_rust_cargo_proc_macro_in_another_target_dir() -> Result<()> {
    let test_info = SccacheTest::new(None)?;
    let root = test_info.tempdir.path();
    let src = root.join("src");
    fs::create_dir_all(src.join("pm/src"))?;
    fs::create_dir_all(src.join("user/src"))?;
    fs::write(
        src.join("Cargo.toml"),
        r#"[workspace]
        members = ["pm", "user"]
        resolver = "2"
        "#,
    )?;
    fs::write(
        src.join("pm/Cargo.toml"),
        r#"[package]
        name = "pm"
        version = "0.1.0"
        edition = "2021"
        [lib]
        proc-macro = true
        "#,
    )?;
    fs::write(
        src.join("pm/src/lib.rs"),
        r#"use proc_macro::TokenStream;
        #[proc_macro]
        pub fn answer(_: TokenStream) -> TokenStream {
            "42".parse().unwrap()
        }
        "#,
    )?;
    fs::write(
        src.join("user/Cargo.toml"),
        r#"[package]
        name = "user"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        pm = { path = "../pm" }
        "#,
    )?;
    fs::write(
        src.join("user/src/lib.rs"),
        "pub fn answer() -> u32 { pm::answer!() }\n",
    )?;

    // The target directory goes on the command line, because sccache hashes every `CARGO_*`
    // variable and an exported CARGO_TARGET_DIR would itself make the keys differ.
    let env = test_info
        .env
        .iter()
        .filter(|(var, _)| *var != "CARGO_TARGET_DIR")
        .cloned()
        .collect::<Vec<_>>();
    for target_dir in ["t1", "target-two"] {
        Command::new(CARGO.as_os_str())
            .args(["build", "--color=never", "--target-dir"])
            .arg(root.join(target_dir))
            .envs(env.iter().cloned())
            .env("CARGO_BUILD_BUILD_DIR", root.join(target_dir))
            .current_dir(&src)
            .assert()
            .try_success()?;
    }

    test_info
        .show_stats()?
        .try_stdout(
            predicates::str::contains(
                r#""cache_hits":{"counts":{"Rust":1},"adv_counts":{"rust":1}}"#,
            )
            .from_utf8(),
        )?
        .try_success()?;
    Ok(())
}
