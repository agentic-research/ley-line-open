//! What a test that boots a real libkrun guest needs from its host: the guest
//! kernel (libkrunfw), a hypervisor-entitled VMM binary, and a static Linux
//! guest program. Shared by the `libkrun_guest_*` and
//! `libkrun_virtiofs_backend` test binaries.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// libkrunfw, the one library the linked VMM loads at run time — or `None`,
/// reported as a skip that is NOT a pass.
///
/// The gate is the actual precondition rather than a blanket opt-out: these
/// tests run wherever `LEYLINE_LIBKRUNFW_PATH` names libkrunfw. libkrun itself
/// is linked into the binary under test, so there is no library path to
/// supply for it. `LEYLINE_REQUIRE_HYPERVISOR` turns absence into a hard
/// failure in any environment that claims it can boot a guest: a green tick
/// that tested nothing is worse than a red one, because nobody investigates it.
pub fn libkrunfw_or_skip() -> Option<PathBuf> {
    let Some(libkrunfw) = std::env::var_os("LEYLINE_LIBKRUNFW_PATH") else {
        assert!(
            std::env::var_os("LEYLINE_REQUIRE_HYPERVISOR").is_none(),
            "LEYLINE_REQUIRE_HYPERVISOR is set, so this environment claims a \
             hypervisor, but LEYLINE_LIBKRUNFW_PATH is not set. Refusing to \
             report a pass for a microVM test that did not boot a microVM."
        );
        eprintln!(
            "SKIPPED (NOT a pass): no hypervisor. This test boots a real libkrun \
             guest and needs LEYLINE_LIBKRUNFW_PATH, plus the {} rustup \
             target. Nothing about the microVM backend was verified by this \
             run. Set LEYLINE_REQUIRE_HYPERVISOR to make this absence fail.",
            guest_target()
        );
        return None;
    };
    Some(
        PathBuf::from(libkrunfw)
            .canonicalize()
            .expect("canonical LEYLINE_LIBKRUNFW_PATH"),
    )
}

/// The variable the platform loader searches for libkrunfw, set to the
/// directory holding it.
pub fn library_path_env(libkrunfw: &Path) -> (&'static str, &Path) {
    let dir = libkrunfw.parent().expect("libkrunfw parent");
    if cfg!(target_os = "macos") {
        ("DYLD_LIBRARY_PATH", dir)
    } else {
        ("LD_LIBRARY_PATH", dir)
    }
}

/// The guest is Linux on the host's architecture.
pub fn guest_target() -> String {
    format!("{}-unknown-linux-musl", std::env::consts::ARCH)
}

/// Compile a one-file Rust program into a static Linux guest executable.
pub fn compile_guest(source: &Path, output: &Path) {
    let status = Command::new("rustc")
        .args(["--edition", "2021", "--target"])
        .arg(guest_target())
        .args([
            "-C",
            "target-feature=+crt-static",
            "-C",
            "linker=rust-lld",
            "-C",
            "strip=symbols",
            "-o",
        ])
        .arg(output)
        .arg(source)
        .status()
        .expect("compile static Linux guest");
    assert!(status.success(), "guest compilation failed: {status}");
}

/// Copy `binary` to `dest` and give the copy the hypervisor entitlement
/// Hypervisor.framework requires (macOS); elsewhere, a plain copy. The copy is
/// what runs: signing the cargo-built original in place would race other test
/// binaries that exec it.
pub fn entitled_copy(binary: &Path, dest: &Path) {
    fs::copy(binary, dest).expect("copy VMM binary for signing");
    sign_krun_worker(dest);
}

/// The worker a guest test runs. `LEYLINE_KRUN_WORKER` names an INSTALLED
/// worker (`task krun-worker:install`'s output; bead ley-line-open-984acf):
/// it runs as installed, unsigned by the test, after
/// `tools/sign_krun_worker.sh --check` proves it carries the hypervisor
/// entitlement, so a pass is a statement about the artifact a user runs.
/// Unset, the cargo-built `binary` is copied to `dest` and signed there.
#[allow(dead_code)] // each test binary uses a subset of this module
pub fn worker_under_test(binary: &Path, dest: &Path) -> PathBuf {
    let Some(installed) = std::env::var_os("LEYLINE_KRUN_WORKER") else {
        entitled_copy(binary, dest);
        return dest.to_path_buf();
    };
    let installed = PathBuf::from(installed);
    assert!(
        installed.is_file(),
        "LEYLINE_KRUN_WORKER names no file: {}",
        installed.display()
    );
    // The entitlement is a macOS rule; elsewhere there is nothing to check.
    if cfg!(target_os = "macos") {
        run_sign_script(&["--check"], &installed);
    }
    eprintln!(
        "guest test runs the installed worker {}",
        installed.display()
    );
    installed
}

/// Sign `binary` in place exactly as the build, install, and release paths
/// do: through `tools/sign_krun_worker.sh`, the single source of the
/// entitlements plist and the codesign flags (bead ley-line-open-984acf). A
/// no-op off macOS.
pub fn sign_krun_worker(binary: &Path) {
    run_sign_script(&[], binary);
}

/// Run `tools/sign_krun_worker.sh <args> <binary>`; panic unless it passes.
///
/// The script is found beside the checkout (every crate that includes this
/// module sits at rs/ll-open/<crate>), or at `LEYLINE_SIGN_KRUN_WORKER`. The
/// variable is for a copy of the workspace without the repository around it:
/// cargo-mutants tests a copy of `rs/` alone, and tools/mutants_diff.sh points
/// it at the real script.
fn run_sign_script(args: &[&str], binary: &Path) {
    let script = std::env::var_os("LEYLINE_SIGN_KRUN_WORKER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tools/sign_krun_worker.sh")
        });
    assert!(
        script.is_file(),
        "the worker signing script {} does not exist; outside a full checkout, \
         set LEYLINE_SIGN_KRUN_WORKER to tools/sign_krun_worker.sh",
        script.display()
    );
    let status = Command::new("/bin/sh")
        .arg(&script)
        .args(args)
        .arg(binary)
        .status()
        .expect("run tools/sign_krun_worker.sh");
    assert!(
        status.success(),
        "tools/sign_krun_worker.sh {args:?} failed for {}: {status}",
        binary.display()
    );
}

/// The shipped `leyline-conn-broker`, which `leyline-runtime` builds: cargo
/// puts it beside the cargo-built `worker` binary. A test that boots a guest
/// with a declared connection fails here, by name, when it was not built.
#[allow(dead_code)] // each test binary uses a subset of this module
pub fn connection_broker(worker: &Path) -> PathBuf {
    let broker = worker
        .parent()
        .expect("the worker's directory")
        .join("leyline-conn-broker");
    assert!(
        broker.is_file(),
        "{} does not exist; build it first: cargo build -p leyline-runtime --bin \
         leyline-conn-broker (`task runtime:test` does)",
        broker.display()
    );
    broker
}
