use std::{env, path::PathBuf, process::Command};

#[path = "build/revision.rs"]
mod revision;

fn main() {
    // Windows: embed a Common Controls v6 manifest dependency in every
    // linked binary, unit-test harness included. Without it, imports that resolve into
    // comctl32 v6 fail at load with STATUS_DLL_INIT_FAILED (0xc0000142).
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") && env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
    for (key, legacy) in [
        ("MERCURY_BUILD", "HERMES_BUILD"),
        ("MERCURY_DESKTOP_VERSION", "HERMES_DESKTOP_VERSION"),
        revision::SOURCE_REVISION_KEYS,
    ] {
        println!("cargo:rerun-if-env-changed={key}");
        println!("cargo:rerun-if-env-changed={legacy}");
        let Some(raw) = env::var_os(key).or_else(|| env::var_os(legacy)) else {
            continue;
        };
        let value = raw.to_str().unwrap_or_else(|| panic!("Invalid Unicode in {key}"));
        assert!(!value.trim().is_empty() && !value.contains(['\n', '\r']), "Invalid {key}");
        if key == "MERCURY_BUILD" {
            assert!(value.parse::<u64>().is_ok(), "Invalid {key}");
        }
        println!("cargo:rustc-env={key}={value}");
        if key == revision::SOURCE_REVISION_KEYS.0 {
            return;
        }
    }
    // Absolute Git paths below can still be valid in the last worktree that used
    // this target directory. Recompute them when Cargo switches checkouts.
    println!("cargo:rerun-if-env-changed=MERCURY_DESKTOP_BUILD_ROOT");
    let Some(root) = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .and_then(|path| path.ancestors().nth(2).map(|path| path.to_owned()))
        .and_then(|path| path.canonicalize().ok())
    else {
        return;
    };
    let git = |args: &[&str]| {
        let output = Command::new("git").arg("-C").arg(&root).args(args).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    if git(&["rev-parse", "--show-toplevel"])
        .and_then(|path| PathBuf::from(path).canonicalize().ok())
        .as_ref() != Some(&root)
    {
        return;
    }
    for path in revision::inputs(&root, &git) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if let Some(revision) = git(&["rev-parse", "HEAD"])
        .filter(|value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        println!("cargo:rustc-env=MERCURY_DESKTOP_SOURCE_REVISION={revision}");
    }
}
