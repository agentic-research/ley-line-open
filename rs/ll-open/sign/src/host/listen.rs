// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 cloister contributors
//
// The helper's unix socket (cloister threat-model row 15.2). A loopback
// connection carries no peer user, so over TCP the bearer token is all that
// names a caller. A unix socket's peer has a user, which the kernel reports.
//
// Three things hold, and each stands without the others:
//
//   - the socket's directory is one only the helper's user can write, and no
//     one else can change what the configured path leads to, so no one else
//     can put their own socket in its place and collect tokens;
//   - the socket's mode is 0600, so only the helper's user and root connect;
//   - a connection whose user `--peer-uid` does not name is closed before a
//     byte of it is read.
//
// The token is still required where it is configured. The peer check says
// which users may speak to the helper, and the token which caller is speaking:
// callers of one user share a uid.

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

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
        // SAFETY: geteuid has no preconditions and cannot fail.
        let user = unsafe { libc::geteuid() };
        let directory = held_directory(parent, user).map_err(refuse)?;
        let bound = directory.join(name);

        // One helper at a time looks at the path and takes it. Otherwise two
        // that start together each remove what the other just bound. The lock
        // is a file no other user can open, since one who could lock it would
        // keep the helper from starting. It stays when the helper ends: a
        // removed one could be locked by one helper and made anew by another.
        let mut lock_name = name.to_owned();
        lock_name.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(lock_name))
            .map_err(failed)?;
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

/// The most symlinks a path may lead through, as the kernel's own limit is.
const MAX_SYMLINKS: usize = 40;

/// The directory `path` names, with no symlink in it, when only `user` can
/// write it and only root or `user` can change where `path` leads. Reads mode
/// bits, not ACLs.
///
/// Callers connect by the path as configured, so the directory that holds a
/// symlink on the way is checked as the directories it leads through are: a
/// user who could replace the link would choose the socket they reach.
fn held_directory(path: &Path, user: u32) -> Result<PathBuf, String> {
    let mut at = PathBuf::from("/");
    let mut rest: Vec<OsString> = components(path);
    let mut links = 0;
    check(&at, user, false)?;
    while let Some(name) = rest.pop() {
        if name == ".." {
            at.pop();
            continue;
        }
        let next = at.join(name);
        let found = std::fs::symlink_metadata(&next)
            .map_err(|e| format!("directory {}: {e}", next.display()))?;
        if found.is_symlink() {
            links += 1;
            if links > MAX_SYMLINKS {
                return Err(format!(
                    "{} leads through too many symlinks",
                    path.display()
                ));
            }
            // In a sticky directory the link's owner can replace it too.
            if !trusted(found.uid(), user) {
                return Err(changeable(&next, &found, user));
            }
            let target = std::fs::read_link(&next)
                .map_err(|e| format!("symlink {}: {e}", next.display()))?;
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            rest.extend(components(&target));
        } else {
            check(&next, user, false)?;
            at = next;
        }
    }
    check(&at, user, true)?;
    Ok(at)
}

/// The names in `path`, last first, `..` included.
fn components(path: &Path) -> Vec<OsString> {
    path.components()
        .rev()
        .filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir))
        .map(|c| c.as_os_str().to_owned())
        .collect()
}

/// `directory` keeps the entries that root and `user` put in it: others may
/// write it only where the sticky bit holds them to their own entries. The
/// `last` directory, which holds the socket, is `user`'s and no one else's to
/// write.
fn check(directory: &Path, user: u32, last: bool) -> Result<(), String> {
    let found = std::fs::symlink_metadata(directory)
        .map_err(|e| format!("directory {}: {e}", directory.display()))?;
    if !found.is_dir() {
        return Err(format!("{} is not a directory", directory.display()));
    }
    let others_write = found.mode() & 0o022 != 0;
    let sticky = found.mode() & 0o1000 != 0;
    let held = if last {
        found.uid() == user && !others_write
    } else {
        trusted(found.uid(), user) && (!others_write || sticky)
    };
    if held {
        Ok(())
    } else {
        Err(changeable(directory, &found, user))
    }
}

/// Root can replace anything `user` holds, so its entries are as good.
fn trusted(owner: u32, user: u32) -> bool {
    owner == user || owner == 0
}

fn changeable(at: &Path, found: &std::fs::Metadata, user: u32) -> String {
    format!(
        "{} (uid {}, mode {:o}) can be changed by a user other than {user}",
        at.display(),
        found.uid(),
        found.mode() & 0o7777,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{Permissions, create_dir, set_permissions};
    use std::os::unix::fs::symlink;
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
        assert_eq!(held_directory(&dir, me()), Ok(dir.clone()));
        assert!(held_directory(&dir, me() + 1).is_err());
        assert!(check(&dir, me(), false).is_ok());
        assert!(check(&dir, me() + 1, false).is_err() || me() == 0);
    }

    #[tokio::test]
    async fn a_symlink_leads_to_the_directory_that_was_checked() {
        let (_root, open) = directory(0o777);
        let (_other, dir) = directory(0o700);
        symlink(&open, dir.join("link")).unwrap();
        assert!(refusal(&dir.join("link/s")).contains("mode 777"));
        create_dir(dir.join("own")).unwrap();
        symlink("own/../own", dir.join("relative")).unwrap();
        let listener = PeerListener::bind(&dir.join("relative/s"), vec![me()]).unwrap();
        assert_eq!(listener.path, dir.join("own/s"));
    }

    /// Callers follow the link whenever they connect, so whoever can replace
    /// it chooses the socket that gets their tokens.
    #[tokio::test]
    async fn a_symlink_another_user_can_replace_is_refused() {
        let (_root, open) = directory(0o777);
        let (_other, dir) = directory(0o700);
        symlink(&dir, open.join("link")).unwrap();
        assert!(refusal(&open.join("link/s")).contains("mode 777"));
        // The sticky bit leaves a link to its owner alone.
        set_permissions(&open, Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(held_directory(&open.join("link"), me()), Ok(dir.clone()));
        if me() == 0 {
            std::os::unix::fs::lchown(open.join("link"), Some(1), None).unwrap();
            assert!(refusal(&open.join("link/s")).contains("uid 1"));
        }
    }

    #[test]
    fn an_entry_is_trusted_from_root_and_the_user_alone() {
        assert!(trusted(501, 501) && trusted(0, 501) && trusted(0, 0));
        assert!(!trusted(502, 501) && !trusted(501, 0));
    }

    #[test]
    fn a_path_leads_through_as_many_symlinks_as_the_kernel_follows() {
        let (_root, dir) = directory(0o700);
        symlink(&dir, dir.join("0")).unwrap();
        for n in 1..=MAX_SYMLINKS {
            symlink((n - 1).to_string(), dir.join(n.to_string())).unwrap();
        }
        let last = MAX_SYMLINKS - 1;
        assert_eq!(
            held_directory(&dir.join(last.to_string()), me()),
            Ok(dir.clone())
        );
        let reason = held_directory(&dir.join(MAX_SYMLINKS.to_string()), me()).unwrap_err();
        assert!(reason.contains("too many symlinks"), "{reason}");
        std::fs::write(dir.join("file"), "").unwrap();
        let reason = held_directory(&dir.join("file"), me()).unwrap_err();
        assert!(reason.contains("not a directory"), "{reason}");
    }

    /// Any user who can read the directory can lock it.
    #[tokio::test]
    async fn a_lock_another_user_can_take_does_not_hold_the_helper_off() {
        let (_root, dir) = directory(0o755);
        let held = std::fs::File::open(&dir).unwrap();
        held.lock().unwrap();
        let path = dir.join("s");
        let bind = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || PeerListener::bind(&path, vec![me()]))
        };
        let bound = tokio::time::timeout(std::time::Duration::from_secs(10), bind).await;
        drop(held);
        bound
            .expect("bind waits for the directory's lock")
            .unwrap()
            .unwrap();
        let mode = std::fs::metadata(dir.join("s.lock")).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o600);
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
