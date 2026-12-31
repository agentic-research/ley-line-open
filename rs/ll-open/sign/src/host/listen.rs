// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 cloister contributors
//
// The helper's unix socket (cloister threat-model row 15.2). A loopback
// connection carries no peer user, so over TCP the bearer token is all that
// names a caller. A unix socket's peer has a user, which the kernel reports.
//
// Three things hold, and each stands without the others:
//
//   - the socket's directory is one only the helper's user can write, so no
//     one else can put their own socket in its place and collect tokens;
//   - the socket's mode is 0600, so only the helper's user and root connect;
//   - a connection whose user `--peer-uid` does not name is closed before a
//     byte of it is read.
//
// The token is still required where it is configured. The peer check says
// which users may speak to the helper, and the token which caller is speaking:
// callers of one user share a uid.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use axum::serve::Listener;
use tokio::net::unix::SocketAddr;
use tokio::net::{UnixListener, UnixStream};

/// Why the socket was not bound.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// A process is listening there.
    #[error("{} is in use", .0.display())]
    InUse(PathBuf),
    /// The path cannot be held as the module preamble says.
    #[error("refusing {}: {reason}", .path.display())]
    Refused { path: PathBuf, reason: String },
    #[error("cannot listen on {}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
}

/// A unix socket that gives only the connections of named users. Its path is
/// removed when it is dropped.
#[derive(Debug)]
pub struct PeerListener {
    socket: UnixListener,
    path: PathBuf,
    peers: Vec<u32>,
}

impl PeerListener {
    /// Listen at `path` for the users `peers`. A socket a dead helper left
    /// there is replaced; anything else found there is refused.
    ///
    /// Must be called within a tokio runtime.
    pub fn bind(path: &Path, peers: Vec<u32>) -> Result<Self, BindError> {
        let refuse = |reason: String| BindError::Refused {
            path: path.to_owned(),
            reason,
        };
        let failed = |source| BindError::Io {
            path: path.to_owned(),
            source,
        };
        if peers.is_empty() {
            return Err(refuse("no peer user is named".to_owned()));
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(refuse("it names no file".to_owned()));
        };
        if !path.is_absolute() {
            return Err(refuse("it is not absolute".to_owned()));
        }
        // The directory that was checked is the one bound in, whatever
        // becomes of a symlink on the way to it.
        let directory = parent.canonicalize().map_err(failed)?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        check_directory(&directory, unsafe { libc::geteuid() }).map_err(refuse)?;
        let bound = directory.join(name);

        // One helper at a time looks at the path and takes it. Otherwise two
        // that start together each remove what the other just bound.
        let lock = std::fs::File::open(&directory).map_err(failed)?;
        lock.lock().map_err(failed)?;
        // A path that cannot be looked at is left to the bind, which fails.
        if let Ok(found) = std::fs::symlink_metadata(&bound) {
            if !found.file_type().is_socket() {
                return Err(refuse("it exists and is not a socket".to_owned()));
            }
            match std::os::unix::net::UnixStream::connect(&bound) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(&bound).map_err(failed)?;
                }
                _ => return Err(BindError::InUse(path.to_owned())),
            }
        }
        // Until the mode is set the peer check alone holds others off.
        let socket = UnixListener::bind(&bound).map_err(failed)?;
        let listener = Self {
            socket,
            path: bound,
            peers,
        };
        std::fs::set_permissions(&listener.path, PermissionsExt::from_mode(0o600))
            .map_err(failed)?;
        Ok(listener)
    }

    fn admits(&self, stream: &UnixStream) -> bool {
        let uid = match stream.peer_cred() {
            Ok(peer) => peer.uid(),
            Err(e) => {
                tracing::warn!(
                    target: "leyline_sign_helper",
                    op = "accept",
                    outcome = "peer_unknown",
                    err = %e,
                );
                return false;
            }
        };
        if self.peers.contains(&uid) {
            return true;
        }
        tracing::warn!(
            target: "leyline_sign_helper",
            op = "accept",
            outcome = "peer_forbidden",
            uid,
        );
        false
    }
}

impl Listener for PeerListener {
    type Io = UnixStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.socket).await;
            if self.admits(&stream) {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.socket.local_addr()
    }
}

impl Drop for PeerListener {
    fn drop(&mut self) {
        // Before the socket closes, so a helper starting now is still told
        // that this one listens and does not bind a path about to go.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Only `user` can write `directory`, and only root or `user` can put another
/// in its place. Reads mode bits, not ACLs.
fn check_directory(directory: &Path, user: u32) -> Result<(), String> {
    for (depth, at) in directory.ancestors().enumerate() {
        let found = std::fs::symlink_metadata(at)
            .map_err(|e| format!("directory {}: {e}", at.display()))?;
        let others_write = found.mode() & 0o022 != 0;
        let sticky = found.mode() & 0o1000 != 0;
        let held = if depth == 0 {
            found.uid() == user && !others_write
        } else {
            (found.uid() == user || found.uid() == 0) && (!others_write || sticky)
        };
        if !held {
            return Err(format!(
                "directory {} (uid {}, mode {:o}) can be changed by a user other than {user}",
                at.display(),
                found.uid(),
                found.mode() & 0o7777,
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{Permissions, create_dir, set_permissions};
    use tokio::io::AsyncReadExt;

    fn me() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// A directory of mode `mode` in a temporary one.
    fn directory(mode: u32) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap().join("d");
        create_dir(&dir).unwrap();
        set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
        (root, dir)
    }

    fn refusal(path: &Path) -> String {
        match PeerListener::bind(path, vec![me()]) {
            Err(BindError::Refused { reason, .. }) => reason,
            other => panic!("{}: {other:?}", path.display()),
        }
    }

    #[tokio::test]
    async fn the_socket_is_private_and_goes_with_its_listener() {
        let (_root, dir) = directory(0o755);
        let path = dir.join("s");
        let listener = PeerListener::bind(&path, vec![me()]).unwrap();
        let mode = std::fs::metadata(&path).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        drop(listener);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_named_user_is_given_and_another_is_closed_unread() {
        let (_root, dir) = directory(0o700);
        let path = dir.join("s");
        let mut listener = PeerListener::bind(&path, vec![me()]).unwrap();
        let _caller = UnixStream::connect(&path).await.unwrap();
        listener.accept().await;

        listener.peers = vec![me() + 1];
        let mut caller = UnixStream::connect(&path).await.unwrap();
        let mut byte = [0];
        tokio::select! {
            _ = listener.accept() => panic!("gave a connection of a user it does not name"),
            read = caller.read(&mut byte) => assert_eq!(read.unwrap(), 0),
        }
    }

    #[tokio::test]
    async fn a_directory_others_can_change_is_refused() {
        for mode in [0o720, 0o702, 0o777, 0o1777] {
            let (_root, dir) = directory(mode);
            let reason = refusal(&dir.join("s"));
            assert!(reason.contains(&format!("mode {mode:o}")), "{reason}");
        }
        let (_root, dir) = directory(0o777);
        create_dir(dir.join("own")).unwrap();
        set_permissions(dir.join("own"), Permissions::from_mode(0o700)).unwrap();
        assert!(refusal(&dir.join("own/s")).contains("mode 777"));
        set_permissions(&dir, Permissions::from_mode(0o1777)).unwrap();
        PeerListener::bind(&dir.join("own/s"), vec![me()]).unwrap();
    }

    #[test]
    fn a_directory_of_another_user_is_refused() {
        let (_root, dir) = directory(0o700);
        assert!(check_directory(&dir, me()).is_ok());
        assert!(check_directory(&dir, me() + 1).is_err());
    }

    #[tokio::test]
    async fn a_symlink_leads_to_the_directory_that_was_checked() {
        let (_root, open) = directory(0o777);
        let (_other, dir) = directory(0o700);
        std::os::unix::fs::symlink(&open, dir.join("link")).unwrap();
        assert!(refusal(&dir.join("link/s")).contains("mode 777"));
    }

    #[tokio::test]
    async fn only_a_dead_socket_is_replaced() {
        let (_root, dir) = directory(0o700);
        let path = dir.join("s");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let live = PeerListener::bind(&path, vec![me()]).unwrap();
        let second = PeerListener::bind(&path, vec![me()]);
        assert!(matches!(second, Err(BindError::InUse(_))), "{second:?}");
        assert!(UnixStream::connect(&path).await.is_ok());
        drop(live);

        // A stream cannot connect to a datagram socket, dead or not.
        let other = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        let second = PeerListener::bind(&path, vec![me()]);
        assert!(matches!(second, Err(BindError::InUse(_))), "{second:?}");
        std::os::unix::net::UnixDatagram::unbound()
            .unwrap()
            .connect(&path)
            .unwrap();
        drop(other);
        std::fs::remove_file(&path).unwrap();

        std::fs::write(&path, "kept").unwrap();
        assert!(refusal(&path).contains("not a socket"));
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");
    }

    #[tokio::test]
    async fn a_path_or_a_list_that_names_nothing_is_refused() {
        assert!(refusal(Path::new("relative/s")).contains("not absolute"));
        assert!(refusal(Path::new("/")).contains("names no file"));
        let (_root, dir) = directory(0o700);
        let unnamed = PeerListener::bind(&dir.join("s"), Vec::new());
        assert!(
            matches!(unnamed, Err(BindError::Refused { .. })),
            "{unnamed:?}"
        );
        assert!(!dir.join("s").exists());
    }
}
