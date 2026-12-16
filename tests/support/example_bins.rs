//! Locate example binaries by asking cargo where it put them.
//!
//! The PTY harnesses used to derive example paths from the running test
//! binary (`current_exe()/../examples`). That breaks whenever cargo's output
//! layout changes: with a separate `build-dir` (configured, or the default in
//! newer cargo), test binaries no longer live under `target/<profile>/deps`.
//! Instead, build the examples with `--message-format=json-render-diagnostics`
//! and read each example's `executable` path from the `compiler-artifact`
//! messages. That is correct for any target/build-dir layout and profile.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Run `cargo build <args> --message-format=json-render-diagnostics` in
/// `workspace_dir` and return a map from example name to executable path.
///
/// Diagnostics still render to stderr as usual. Panics if the build fails.
pub fn build_examples(workspace_dir: &Path, args: &[&str]) -> HashMap<String, PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut child = Command::new(&cargo)
        .arg("build")
        .args(args)
        .arg("--message-format=json-render-diagnostics")
        .current_dir(workspace_dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| {
            panic!(
                "failed to spawn cargo build in {}: {e}",
                workspace_dir.display()
            )
        });

    let mut bins = HashMap::new();
    let stdout = child.stdout.take().expect("cargo stdout piped");
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("read cargo output");
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg["reason"] != "compiler-artifact" {
            continue;
        }
        let is_example = msg["target"]["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|k| k == "example"));
        if !is_example {
            continue;
        }
        if let (Some(name), Some(exe)) =
            (msg["target"]["name"].as_str(), msg["executable"].as_str())
        {
            bins.insert(name.to_string(), PathBuf::from(exe));
        }
    }

    let status = child.wait().expect("wait for cargo build");
    assert!(
        status.success(),
        "cargo build {args:?} failed in {}",
        workspace_dir.display()
    );
    bins
}

/// Look up an example built by [`build_examples`], asserting it exists on disk.
pub fn example_path(bins: &HashMap<String, PathBuf>, name: &str) -> PathBuf {
    let bin = bins
        .get(name)
        .unwrap_or_else(|| panic!("example `{name}` was not produced by the build"))
        .clone();
    assert!(
        bin.exists(),
        "example binary missing after build: {}",
        bin.display()
    );
    bin
}
