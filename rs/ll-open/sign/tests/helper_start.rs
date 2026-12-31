// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 cloister contributors
//
// `leyline-sign-helper` as a process: what it refuses to start with, and what
// a caller on its unix socket gets.

#![cfg(all(feature = "host", unix))]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

const TOKENS: (&str, &str) = ("LEYLINE_SIGN_CALLER_TOKENS", "vault=tok-v,notme=tok-n");

fn helper(args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_leyline-sign-helper"));
    command
        .env_clear()
        .args(args)
        .envs(env.iter().copied())
        .stderr(Stdio::piped());
    command
}

/// The exit code and log of a helper that must not start.
fn refused(args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    match Running::try_start(args, env) {
        Ok(_) => panic!("{args:?} started"),
        Err(refusal) => refusal,
    }
}

struct Running(Child);

impl Running {
    fn start(args: &[&str], env: &[(&str, &str)]) -> Self {
        Self::try_start(args, env).unwrap_or_else(|(_, log)| panic!("{log}"))
    }

    /// A helper that listens, or the exit code and log of one that does not.
    fn try_start(args: &[&str], env: &[(&str, &str)]) -> Result<Self, (i32, String)> {
        let mut running = Self(helper(args, env).spawn().unwrap());
        let mut log = String::new();
        let mut lines = BufReader::new(running.0.stderr.take().unwrap());
        while !log.contains("leyline-sign-helper listening") {
            if lines.read_line(&mut log).unwrap() == 0 {
                let status = running.0.wait().unwrap();
                return Err((status.code().unwrap(), log));
            }
        }
        // Keep reading, so the helper never waits on a full pipe.
        std::thread::spawn(move || std::io::copy(&mut lines, &mut std::io::sink()));
        Ok(running)
    }

    /// The exit code after SIGTERM.
    fn stop(mut self) -> i32 {
        let pid = self.0.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        self.0.wait().unwrap().code().unwrap()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn uid() -> u32 {
    std::fs::metadata("/proc/self")
        .or_else(|_| std::fs::metadata(std::env::var("HOME").unwrap()))
        .unwrap()
        .uid()
}

/// A directory only this user can write, with a key in it.
fn private() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o700)).unwrap();
    let key = dir.path().join("kek");
    std::fs::write(&key, "the key").unwrap();
    std::fs::set_permissions(&key, PermissionsExt::from_mode(0o600)).unwrap();
    let socket = dir.path().join("helper.sock");
    let url = format!("file://{}", key.display());
    (dir, socket, url)
}

/// The status and body of `GET /resolve?url=<url>`, or nothing if the helper
/// closed the connection.
fn resolve(socket: &PathBuf, token: &str, url: &str) -> Option<(u16, String)> {
    let mut stream = UnixStream::connect(socket).unwrap();
    // The helper may already have closed it.
    let _ = write!(
        stream,
        "GET /resolve?url={url} HTTP/1.1\r\nhost: helper\r\nauthorization: Bearer {token}\r\nconnection: close\r\n\r\n"
    );
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    let (head, body) = reply.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Some((status, body.to_owned()))
}

#[test]
fn a_caller_on_the_socket_is_checked_by_user_and_by_token() {
    let (_dir, socket, url) = private();
    let bind = format!("unix:{}", socket.display());
    let allow = format!("vault={url};notme=file:///other");
    let env = [TOKENS, ("LEYLINE_SIGN_RESOLVE_ALLOW", allow.as_str())];

    let me = uid().to_string();
    let args = ["--bind", &bind, "--peer-uid", &me, "--require-auth"];
    let running = Running::start(&args, &env);
    assert_eq!(std::fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
    let reply = resolve(&socket, "tok-v", &url).unwrap();
    assert_eq!(reply, (200, "the key".to_owned()));
    assert_eq!(resolve(&socket, "tok-n", &url).unwrap().0, 403);
    assert_eq!(resolve(&socket, "tok-?", &url).unwrap().0, 401);

    let (code, log) = refused(&args, &env);
    assert_eq!(code, 3, "{log}");
    assert_eq!(running.stop(), 0);
    assert!(!socket.exists());

    let other = (uid() + 1).to_string();
    let _running = Running::start(&["--bind", &bind, "--peer-uid", &other], &env);
    assert_eq!(resolve(&socket, "tok-v", &url), None);
}

#[test]
fn a_bind_the_helper_cannot_hold_is_refused() {
    let (dir, socket, _) = private();
    let bind = format!("unix:{}", socket.display());
    let me = uid().to_string();
    for args in [
        vec!["--bind", &bind],
        vec!["--bind", "unix:helper.sock", "--peer-uid", &me],
        vec!["--bind", "127.0.0.1:0", "--peer-uid", &me],
        vec!["--bind", "0.0.0.0:0"],
        vec!["--bind", "nowhere"],
    ] {
        let (code, log) = refused(&args, &[]);
        assert_eq!(code, 2, "{args:?}: {log}");
    }
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (code, log) = refused(&["--bind", &held.local_addr().unwrap().to_string()], &[]);
    assert_eq!(code, 3, "{log}");
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o770)).unwrap();
    let (code, log) = refused(&["--bind", &bind, "--peer-uid", &me], &[]);
    assert_eq!(code, 2, "{log}");
    assert!(log.contains("mode 770"), "{log}");
}

#[test]
fn a_resolve_list_that_names_a_signing_key_or_nothing_is_refused() {
    const NAME: &str = "LEYLINE_SIGN_RESOLVE_ALLOW";
    let args = ["--bind", "127.0.0.1:0", "--require-resolve-allow"];
    for (value, said) in [
        ("keychain://com.cloister/master-sk", "signing-key substring"),
        (
            "vault=keychain://com.cloister/master-sk",
            "signing-key substring",
        ),
        ("vault=file:///k;keychain://k", "missing '='"),
        ("", "--require-resolve-allow is set"),
    ] {
        let (code, log) = refused(&args, &[(NAME, value)]);
        assert_eq!(code, 2, "{value}: {log}");
        assert!(log.contains(said), "{value}: {log}");
    }
    let sign = ("LEYLINE_SIGN_SIGN_ALLOW", "router=file:///keys/root");
    let (code, log) = refused(&args, &[(NAME, "vault=file:///keys/"), sign]);
    assert_eq!(code, 2, "{log}");
    assert!(log.contains("LEYLINE_SIGN_SIGN_ALLOW signs with"), "{log}");
    let _running = Running::start(&args, &[(NAME, "vault=file:///k/"), sign]);
}
