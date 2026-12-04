//! The one way this crate confines a process with nono (bead
//! `ley-line-open-416b14`).
//!
//! On Linux, `nono::Sandbox::apply_auto` reports how it enforced the network
//! clause when Landlock alone could not: [`SeccompNetFallback`]. Two of its
//! answers are complete: `None` (Landlock enforced it, or there was nothing
//! to filter) and `BlockAll` (a seccomp filter installed inline). `ProxyOnly`
//! is not: its filter must be installed after a fork, by a supervisor that
//! polls its notify descriptor, and no process here does that, so the
//! process would run with TCP unenforced while its digest commits to the
//! clause. Discarding the value accepted that silently; [`apply`] refuses
//! it. The sandbox is already in force when the refusal is made, so the
//! caller ends without running anything under it.
//!
//! On macOS the profile is applied whole, with nothing left over.
//!
//! The native worker, the libkrun worker (its VMM) and the connection broker
//! all confine through [`apply`]; `nono_apply_is_called_only_here` holds
//! every other call site of `apply_auto` in this crate's sources to zero.
//!
//! [`SeccompNetFallback`]: https://docs.rs/nono/latest/nono/sandbox/enum.SeccompNetFallback.html

use std::fmt;

use nono::CapabilitySet;

/// Why a process could not be confined as asked.
#[derive(Debug)]
pub(crate) enum SandboxFailure {
    /// nono refused or failed to apply the policy.
    Nono(nono::NonoError),
    /// nono applied the policy, and left part of it to a step nothing here
    /// performs. Linux only: macOS applies the whole profile at once.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Incomplete(String),
}

impl fmt::Display for SandboxFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nono(error) => write!(f, "{error}"),
            Self::Incomplete(detail) => f.write_str(detail),
        }
    }
}

/// Confine the calling process with `capabilities`, irreversibly, and
/// succeed only when everything the policy asks for is in force.
pub(crate) fn apply(capabilities: &CapabilitySet) -> Result<(), SandboxFailure> {
    complete(nono::Sandbox::apply_auto(capabilities).map_err(SandboxFailure::Nono)?)
}

/// Whether what `apply_auto` left in force is the whole policy.
#[cfg(target_os = "linux")]
fn complete(fallback: nono::sandbox::SeccompNetFallback) -> Result<(), SandboxFailure> {
    use nono::sandbox::SeccompNetFallback;
    match fallback {
        SeccompNetFallback::None | SeccompNetFallback::BlockAll => Ok(()),
        SeccompNetFallback::ProxyOnly { proxy_port, .. } => {
            Err(SandboxFailure::Incomplete(format!(
                "network confinement fell back to a seccomp proxy filter (port {proxy_port}) \
                 that must be installed after a fork, and this process installs none; \
                 refusing to run with TCP unenforced"
            )))
        }
    }
}

/// macOS applies the whole profile at once.
#[cfg(not(target_os = "linux"))]
fn complete(_: ()) -> Result<(), SandboxFailure> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each fallback maps to accept or refuse; a `complete` that accepted
    /// everything, as discarding the value did, fails here.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_complete_network_fallback_is_accepted() {
        use nono::sandbox::SeccompNetFallback;
        assert!(complete(SeccompNetFallback::None).is_ok());
        assert!(complete(SeccompNetFallback::BlockAll).is_ok());
        let refused = complete(SeccompNetFallback::ProxyOnly {
            proxy_port: 3128,
            bind_ports: vec![8080],
        })
        .unwrap_err();
        assert!(matches!(refused, SandboxFailure::Incomplete(_)));
        assert!(refused.to_string().contains("3128"), "{refused}");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn macos_leaves_nothing_to_install() {
        assert!(complete(()).is_ok());
    }

    /// Every site that confines a process goes through [`apply`]: a call to
    /// nono's `apply_auto` anywhere else in this crate's sources is one whose
    /// fallback could be dropped again. Comments and this file excepted.
    #[test]
    fn nono_apply_is_called_only_here() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let mut callers = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs")
                    || path.ends_with("backends/sandbox.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (number, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or_default();
                    if code.contains("apply_auto(") || code.contains("apply_landlock(") {
                        callers.push(format!("{}:{}", path.display(), number + 1));
                    }
                }
            }
        }
        assert!(
            callers.is_empty(),
            "confine through backends::sandbox::apply: {callers:#?}"
        );
    }
}
