// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use std::{env, path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

// Reftable leaves HEAD and refs/heads as static placeholders. Watch the
// table lists for the current worktree and the shared branch references.
fn watch_reftable() -> bool {
    let Some(dirs) = git(&["rev-parse", "--git-dir", "--git-common-dir"]) else {
        return false;
    };
    let mut tables: Vec<_> = dirs
        .lines()
        .map(|dir| Path::new(dir).join("reftable/tables.list"))
        .filter(|path| path.is_file())
        .collect();
    tables.dedup();
    for path in &tables {
        println!("cargo::rerun-if-changed={}", path.display());
    }
    !tables.is_empty()
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=XAX_REVISION");
    let mut version = env!("CARGO_PKG_VERSION").to_owned();
    // Don't attribute a source archive to an unrelated enclosing checkout.
    let revision = if Path::new(".git").exists() {
        // Resolve paths through Git so linked worktrees track the right ref.
        if !watch_reftable()
            && let Some(head) = git(&["rev-parse", "--symbolic-full-name", "HEAD"])
            && let Some(paths) = git(&["rev-parse", "--git-path", "HEAD", "--git-path", &head])
        {
            for path in paths.lines() {
                // Packed branches have no loose ref. Watch its directory for
                // the next commit and packed-refs for updates in the meantime.
                if let Some(input) = Path::new(path).ancestors().find(|p| p.exists()) {
                    println!("cargo::rerun-if-changed={}", input.display());
                    if input.is_dir()
                        && let Some(packed) = git(&["rev-parse", "--git-path", "packed-refs"])
                        && Path::new(&packed).is_file()
                    {
                        println!("cargo::rerun-if-changed={packed}");
                    }
                }
            }
        }
        git(&["rev-parse", "--short=12", "HEAD"])
    } else {
        // SteamOS streams only build inputs into the container.
        env::var("XAX_REVISION").ok()
    };
    if let Some(rev) = revision
        && (12..=64).contains(&rev.len())
        && rev.bytes().all(|b| b.is_ascii_hexdigit())
    {
        version.push_str(&format!(" ({rev})"));
    }
    println!("cargo::rustc-env=XAX_VERSION={version}");
}
