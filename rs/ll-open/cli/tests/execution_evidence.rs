//! `leyline execution-daemon --trust-key FILE --evidence-store DIR` installs
//! the real evidence verifier, end to end over the control socket (bead
//! `ley-line-open-410921`).
//!
//! The daemon runs the native backend with an empty catalog, so a start that
//! passes authorization fails next, at catalog resolution, with
//! `IdentityPolicyMismatch`. That error is the proof a grant was
//! authenticated: every authentication failure is `Unauthenticated` and
//! carries the typed rejection token, and the two never coexist.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use capnp::message::{Builder, ReaderOptions};
use leyline_public_schema::execution_capnp;
use leyline_runtime::authorization::{
    EXECUTION_CAPABILITY, EXECUTION_SCHEMA_VERSION, GRANT_SIGNATURE_PAYLOAD_TYPE, canonical_digest,
    derive_run_id, grant_signing_bytes,
};
use leyline_runtime::cas_evidence::{CasEvidenceStore, TrustKey};
use serde_json::{Value, json};

const GRANT_ID: &str = "grant-cli";
const REPLAY_KEY: &str = "replay-cli";

fn signer(seed: u8) -> leyline_envelope::Ed25519RootSigner {
    leyline_envelope::Ed25519RootSigner::from_seed(&[seed; 32])
}

fn set_digest(mut digest: execution_capnp::digest_ref::Builder<'_>, value: &str) {
    digest.set_algorithm("blake3-256");
    digest.set_value(value);
}

fn spec_bytes() -> Vec<u8> {
    let mut message = Builder::new_default();
    let mut spec = message.init_root::<execution_capnp::run_spec::Builder<'_>>();
    spec.set_schema_version(EXECUTION_SCHEMA_VERSION);
    let mut executable = spec.reborrow().init_executable();
    executable.set_media_type("application/test-executable");
    set_digest(executable.reborrow().init_digest(), &"c".repeat(64));
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).expect("serialize spec");
    bytes
}

fn spec_hex(spec: &[u8]) -> String {
    canonical_digest(spec)
        .expect("spec digest")
        .strip_prefix("blake3-256:")
        .expect("prefix")
        .to_owned()
}

fn evidence_envelope(signer: &leyline_envelope::Ed25519RootSigner, spec: &[u8]) -> Vec<u8> {
    let run_id = derive_run_id(
        &canonical_digest(spec).expect("spec digest"),
        GRANT_ID,
        REPLAY_KEY,
    );
    let statement = leyline_envelope::Statement::new(
        [
            "issuerEvidence",
            "workloadIdentityEvidence",
            "actorProvenanceEvidence",
        ]
        .into_iter()
        .map(|role| leyline_envelope::Subject::with_digest(role, "blake3", &run_id))
        .collect(),
        "https://rosary.dev/Handoff/v1",
        json!({"dispatchId": "dispatch-cli"}),
    );
    leyline_envelope::Envelope::sign(&statement, signer).to_json_vec()
}

/// A native-backend grant over `spec` naming `evidence_digest` for every
/// role, signed by `signer` or unsigned.
fn grant_bytes(
    spec: &[u8],
    evidence_digest: &str,
    signer: Option<&leyline_envelope::Ed25519RootSigner>,
) -> Vec<u8> {
    let evidence_hex = evidence_digest
        .strip_prefix("blake3-256:")
        .expect("evidence digest domain");
    let mut message = Builder::new_default();
    let mut grant = message.init_root::<execution_capnp::run_grant::Builder<'_>>();
    grant.set_grant_id(GRANT_ID);
    grant.set_expires_at_unix_ms(u64::MAX);
    grant.set_replay_key(REPLAY_KEY);
    set_digest(grant.reborrow().init_run_spec_digest(), &spec_hex(spec));
    let in_toto = |mut evidence: execution_capnp::evidence_ref::Builder<'_>| {
        evidence.set_media_type("application/vnd.in-toto+json");
        set_digest(evidence.init_digest(), evidence_hex);
    };
    in_toto(grant.reborrow().init_issuer_evidence());
    in_toto(grant.reborrow().init_workload_identity_evidence());
    in_toto(grant.reborrow().init_actor_provenance_evidence());
    set_digest(grant.reborrow().init_confinement_digest(), &"b".repeat(64));
    grant.set_backend_class(execution_capnp::BackendClass::Native);
    let mut capability = grant.reborrow().init_capabilities(1).get(0);
    capability.set_grant(EXECUTION_CAPABILITY);
    capability.set_interface(EXECUTION_SCHEMA_VERSION);
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).expect("serialize grant");
    let Some(signer) = signer else {
        return bytes;
    };
    let value = leyline_envelope::sign_payload(
        GRANT_SIGNATURE_PAYLOAD_TYPE,
        &grant_signing_bytes(&bytes).expect("signing bytes"),
        signer,
    );
    let mut signature = message
        .get_root::<execution_capnp::run_grant::Builder<'_>>()
        .expect("grant root")
        .init_signature();
    signature.set_algorithm("ed25519");
    signature.set_key_id(&TrustKey::new(signer.verifying_key()).kid);
    signature.set_value(&value);
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).expect("serialize signed grant");
    bytes
}

fn spec_json(bytes: &[u8]) -> Value {
    let message =
        capnp::serialize::read_message(&mut &bytes[..], ReaderOptions::new()).expect("read spec");
    let root = message
        .get_root::<execution_capnp::run_spec::Reader<'_>>()
        .expect("spec root");
    serde_json::from_str(&capnp_json::to_json(root).expect("spec json")).expect("parse")
}

fn grant_json(bytes: &[u8]) -> Value {
    let message =
        capnp::serialize::read_message(&mut &bytes[..], ReaderOptions::new()).expect("read grant");
    let root = message
        .get_root::<execution_capnp::run_grant::Reader<'_>>()
        .expect("grant root");
    serde_json::from_str(&capnp_json::to_json(root).expect("grant json")).expect("parse")
}

fn call(sock: &Path, request: Value) -> Value {
    let mut stream = UnixStream::connect(sock).expect("connect daemon socket");
    stream
        .write_all(format!("{request}\n").as_bytes())
        .expect("send request");
    stream
        .shutdown(std::net::Shutdown::Write)
        .expect("end request");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read reply");
    serde_json::from_str(&line).unwrap_or_else(|error| panic!("reply {line:?}: {error}"))
}

/// The files an execution daemon needs, in one temporary directory.
struct Host {
    dir: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        for sub in ["cas", "runs", "home", "evidence"] {
            std::fs::create_dir_all(dir.path().join(sub)).expect("mkdir");
        }
        // The native backend only needs the worker to exist: every start in
        // this file stops before a worker is spawned.
        std::fs::write(dir.path().join("worker"), "#!/bin/sh\nexit 1\n").expect("worker");
        std::fs::write(dir.path().join("catalog.json"), r#"{"entries":[]}"#).expect("catalog");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn trust_key(&self, name: &str, signer: &leyline_envelope::Ed25519RootSigner) -> PathBuf {
        let path = self.path(name);
        let hex: String = signer
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        std::fs::write(&path, hex).expect("trust key");
        path
    }

    fn command(&self, verifier_args: &[&std::ffi::OsStr]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_leyline"));
        command
            .arg("execution-daemon")
            .arg("--backend")
            .arg("native")
            .arg("--arena")
            .arg(self.path("daemon.arena"))
            .arg("--control")
            .arg(self.path("daemon.ctrl"))
            .arg("--cas-root")
            .arg(self.path("cas"))
            .arg("--run-root")
            .arg(self.path("runs"))
            .arg("--worker")
            .arg(self.path("worker"))
            .arg("--catalog")
            .arg(self.path("catalog.json"))
            .args(verifier_args)
            .env("HOME", self.path("home"))
            .stdin(Stdio::null());
        command
    }

    /// Run a daemon that must refuse to start, and return its output.
    fn refuses(&self, verifier_args: &[&std::ffi::OsStr]) -> Output {
        let child = self
            .command(verifier_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn leyline execution-daemon");
        let pid = child.id();
        let (done, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        let output = match exited.recv_timeout(Duration::from_secs(30)) {
            Ok(output) => output.expect("daemon output"),
            Err(_) => {
                // SAFETY: signalling a child this test spawned and still owns.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
                panic!("the daemon started with {verifier_args:?}; it must refuse");
            }
        };
        assert!(
            !output.status.success(),
            "a refused configuration exits non-zero: {verifier_args:?}"
        );
        output
    }

    fn daemon(&self, verifier_args: &[&std::ffi::OsStr]) -> Daemon {
        let log = std::fs::File::create(self.path("daemon.log")).expect("log");
        let child = self
            .command(verifier_args)
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .spawn()
            .expect("spawn leyline execution-daemon");
        let mut daemon = Daemon {
            child,
            sock: self.path("daemon.sock"),
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if daemon.sock.exists() && UnixStream::connect(&daemon.sock).is_ok() {
                break;
            }
            if let Some(status) = daemon.child.try_wait().expect("poll daemon") {
                panic!(
                    "the daemon exited ({status}); log:\n{}",
                    std::fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the daemon socket never answered"
            );
            // Every wait is a poll of the condition itself, as in
            // guest_harness: no fixed sleep.
            std::thread::yield_now();
        }
        let provision = call(
            &daemon.sock,
            json!({
                "op": "llo_execution_provision",
                "backendClass": "native",
                "idempotencyKey": "provision-cli",
            }),
        );
        assert_ne!(provision["ok"], false, "provision: {provision}");
        daemon
    }
}

struct Daemon {
    child: Child,
    sock: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    /// The error a start reports. Every start in this file fails: either at
    /// authentication or, once authenticated, at the empty catalog.
    fn start_error(&self, spec: &[u8], grant: &[u8]) -> String {
        let reply = call(
            &self.sock,
            json!({
                "op": "llo_execution_start",
                "spec": spec_json(spec),
                "grant": grant_json(grant),
            }),
        );
        assert_eq!(reply["ok"], false, "start must fail here: {reply}");
        reply["error"].as_str().expect("error text").to_owned()
    }
}

#[test]
fn trust_key_and_evidence_store_install_the_real_verifier() {
    let host = Host::new();
    let issuer = signer(61);
    let stranger = signer(62);
    let trust_key = host.trust_key("issuer.key", &issuer);
    let evidence_store = host.path("evidence");
    let spec = spec_bytes();
    let digest = CasEvidenceStore::open(&evidence_store)
        .expect("evidence store")
        .insert(&evidence_envelope(&issuer, &spec))
        .expect("insert evidence");

    let daemon = host.daemon(&[
        "--trust-key".as_ref(),
        trust_key.as_os_str(),
        "--evidence-store".as_ref(),
        evidence_store.as_os_str(),
    ]);

    let accepted = daemon.start_error(&spec, &grant_bytes(&spec, &digest, Some(&issuer)));
    assert!(
        accepted.starts_with("IdentityPolicyMismatch:") && accepted.contains("trusted catalog"),
        "a validly signed grant passes authentication and reaches the catalog: {accepted}"
    );

    let missing = format!("blake3-256:{}", "e".repeat(64));
    for (name, grant, token) in [
        (
            "unsigned",
            grant_bytes(&spec, &digest, None),
            "grant-unsigned",
        ),
        (
            "wrong key",
            grant_bytes(&spec, &digest, Some(&stranger)),
            "untrusted-signer",
        ),
        (
            "missing evidence",
            grant_bytes(&spec, &missing, Some(&issuer)),
            "evidence-missing",
        ),
    ] {
        let error = daemon.start_error(&spec, &grant);
        assert!(
            error.starts_with(&format!("Unauthenticated: {token}: ")),
            "{name}: {error}"
        );
    }
}

#[test]
fn without_a_verifier_configuration_every_start_is_refused() {
    let host = Host::new();
    let issuer = signer(63);
    let spec = spec_bytes();
    let digest = CasEvidenceStore::open(&host.path("evidence"))
        .expect("evidence store")
        .insert(&evidence_envelope(&issuer, &spec))
        .expect("insert evidence");
    let daemon = host.daemon(&[]);
    let error = daemon.start_error(&spec, &grant_bytes(&spec, &digest, Some(&issuer)));
    assert!(
        error.starts_with("Unauthenticated:") && error.contains("no trusted verifier"),
        "{error}"
    );
}

#[test]
fn a_partial_or_invalid_verifier_configuration_refuses_startup() {
    let host = Host::new();
    let good = host.trust_key("good.key", &signer(64));
    let bad = host.path("bad.key");
    std::fs::write(&bad, "not a key").expect("bad key");
    let store = host.path("evidence");

    let stderr = |output: Output| String::from_utf8_lossy(&output.stderr).into_owned();

    let output = stderr(host.refuses(&["--trust-key".as_ref(), good.as_os_str()]));
    assert!(output.contains("--evidence-store"), "{output}");

    let output = stderr(host.refuses(&["--evidence-store".as_ref(), store.as_os_str()]));
    assert!(output.contains("--trust-key"), "{output}");

    let output = stderr(host.refuses(&[
        "--trust-key".as_ref(),
        bad.as_os_str(),
        "--evidence-store".as_ref(),
        store.as_os_str(),
    ]));
    assert!(output.contains("bad.key"), "{output}");

    let absent = host.path("absent-store");
    let output = stderr(host.refuses(&[
        "--trust-key".as_ref(),
        good.as_os_str(),
        "--evidence-store".as_ref(),
        absent.as_os_str(),
    ]));
    assert!(output.contains("absent-store"), "{output}");
    assert!(
        !absent.exists(),
        "a refused store directory is never created"
    );

    let output = stderr(host.refuses(&[
        "--allow-unverified-evidence".as_ref(),
        "--trust-key".as_ref(),
        good.as_os_str(),
        "--evidence-store".as_ref(),
        store.as_os_str(),
    ]));
    assert!(output.contains("--allow-unverified-evidence"), "{output}");
}

fn execution_author(command: &str, input: &Value) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_leyline"))
        .args(["execution-author", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start author command");
    serde_json::to_writer(child.stdin.take().unwrap(), input).unwrap();
    child.wait_with_output().unwrap()
}

fn author_json(command: &str, input: &Value) -> Value {
    let result = execution_author(command, input);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn non_rust_issuer_prepares_signed_artifacts_the_daemon_accepts() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let issuer = leyline_envelope::Ed25519RootSigner::from_seed(&[88; 32]);
    let original_spec = spec_bytes();
    let prepared = author_json(
        "spec",
        &json!({"spec": spec_json(&original_spec), "grantId": GRANT_ID, "replayKey": REPLAY_KEY}),
    );
    assert_eq!(prepared["runSpecDigest"]["value"], spec_hex(&original_spec));
    assert_eq!(
        prepared["runId"],
        derive_run_id(
            &canonical_digest(&original_spec).unwrap(),
            GRANT_ID,
            REPLAY_KEY
        )
    );

    let mut evidence = json!({
        "runId": prepared["runId"],
        "roles": ["issuerEvidence", "workloadIdentityEvidence", "actorProvenanceEvidence"],
        "predicateType": "https://rosary.dev/Handoff/v1",
        "predicate": {"dispatchId": "dispatch-cli"}
    });
    let sign = |payload: &Value| {
        let bytes = URL_SAFE_NO_PAD.decode(payload.as_str().unwrap()).unwrap();
        json!({
            "signature_b64": URL_SAFE_NO_PAD.encode(issuer.sign_message(&bytes).to_bytes()),
            "pubkey_b64": URL_SAFE_NO_PAD.encode(issuer.verifying_key().to_bytes()),
            // leyline-sign-helper's /sign response as it comes, with its
            // own kid; the emitted keyid is still the canonical kid.
            "kid": "helper-kid"
        })
    };
    let payload = author_json("evidence", &evidence);
    evidence["signature"] = sign(&payload["payload_b64"]);
    let signed = author_json("evidence", &evidence);
    let envelope = signed["envelope"].as_str().unwrap().as_bytes();
    assert_eq!(envelope, evidence_envelope(&issuer, &original_spec));

    let digest = signed["evidence"]["digest"]["value"].as_str().unwrap();
    let mut unsigned = grant_json(&grant_bytes(
        &original_spec,
        &format!("blake3-256:{digest}"),
        None,
    ));
    unsigned["issuerEvidence"] = signed["evidence"].clone();
    let mut grant = json!({"grant": unsigned});
    let payload = author_json("grant", &grant);
    grant["signature"] = sign(&payload["payload_b64"]);
    let signed_grant = author_json("grant", &grant);
    assert_eq!(
        signed_grant["grant"],
        grant_json(&grant_bytes(
            &original_spec,
            &format!("blake3-256:{digest}"),
            Some(&issuer)
        ))
    );
    grant["grant"]["replayKey"] = json!("changed-after-signing");
    assert!(!execution_author("grant", &grant).status.success());

    let host = Host::new();
    let evidence_store = host.path("evidence");
    CasEvidenceStore::open(&evidence_store)
        .unwrap()
        .insert(envelope)
        .unwrap();
    let trust_key = host.trust_key("issuer.key", &issuer);
    let daemon = host.daemon(&[
        "--trust-key".as_ref(),
        trust_key.as_os_str(),
        "--evidence-store".as_ref(),
        evidence_store.as_os_str(),
    ]);
    let reply = call(
        &daemon.sock,
        json!({
            "op": "llo_execution_start", "spec": prepared["spec"], "grant": signed_grant["grant"]
        }),
    );
    assert!(
        reply["error"].as_str().unwrap().contains("trusted catalog"),
        "{reply}"
    );
}

#[test]
fn the_catalog_command_admits_a_served_workspace_only_for_a_serving_daemon() {
    let catalog = json!({"entries": [{
        "artifactDigest": format!("blake3-256:{}", "a".repeat(64)),
        "mediaType": "application/vnd.leyline.agent.v1",
        "rootfs": {"algorithm": "blake3-256", "value": "b".repeat(64)},
        "executable": "bin/agent",
        "workspaceInputs": [{"name": "repo", "served": true}],
    }]});
    let refused = execution_author("catalog", &json!({"catalog": catalog}));
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("source-backed workspace provider"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let admitted = author_json(
        "catalog",
        &json!({"catalog": catalog, "servesWorkspace": true}),
    );
    assert_eq!(admitted, catalog);
}

/// A key capnp_json would skip is refused before anything is signed, so the
/// signed bytes are the bytes the caller wrote (bead ley-line-open-7c72ef).
#[test]
fn execution_author_refuses_keys_the_wire_would_drop() {
    let spec = spec_json(&spec_bytes());
    let stderr = |output: std::process::Output| {
        assert!(!output.status.success());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let spec_input =
        |spec: &Value| json!({"spec": spec, "grantId": GRANT_ID, "replayKey": REPLAY_KEY});

    let mut retired = spec.clone();
    retired["requestedLimits"] = json!({"memoryBytes": 1024});
    let error = stderr(execution_author("spec", &spec_input(&retired)));
    assert!(
        error.contains("spec.requestedLimits.memoryBytes"),
        "{error}"
    );
    assert!(error.contains("memory.limit"), "{error}");

    let mut misspelled = spec.clone();
    misspelled["workspaceInputz"] = json!([]);
    let error = stderr(execution_author("spec", &spec_input(&misspelled)));
    assert!(
        error.contains("spec.workspaceInputz is not an execution/v1 field"),
        "{error}"
    );

    let digest = format!("blake3-256:{}", "c".repeat(64));
    let unsigned = grant_json(&grant_bytes(&spec_bytes(), &digest, None));
    let mut retired = unsigned.clone();
    retired["limits"] = json!({"cpuMillis": 5});
    let error = stderr(execution_author("grant", &json!({"grant": retired})));
    assert!(error.contains("grant.limits.cpuMillis"), "{error}");

    let mut misspelled = unsigned.clone();
    misspelled["expiresAtt"] = json!("0");
    let error = stderr(execution_author("grant", &json!({"grant": misspelled})));
    assert!(
        error.contains("grant.expiresAtt is not an execution/v1 field"),
        "{error}"
    );

    let prepared = author_json("grant", &json!({"grant": unsigned}));
    assert_eq!(prepared["grant"], unsigned, "the grant the payload covers");
    assert!(prepared["payload_b64"].is_string());
}

/// The `connections-canonical.json` vector as a grant carries it: the
/// canonical document text and its pinned `connectionsDigest`.
fn connections_vector() -> (String, String) {
    let vector =
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../ll-core/schema-spec/connections/v1/test-vectors/connections-canonical.json",
        ))
        .expect("the connections/v1 vector ships with the schema");
    let document = leyline_schema_spec::connections::parse(&vector).expect("a valid vector");
    // Pinned in connections/v1/CONNECTIONS_DIGESTS.blake3.
    assert_eq!(
        document.digest_hex(),
        "9653bdf60e626486d61f63249853462e77dc74a7600d54848c6053bcd0470996"
    );
    (
        String::from_utf8(document.canonical_bytes()).expect("canonical UTF-8"),
        document.digest_hex(),
    )
}

fn with_connections(grant: &mut Value, document: &str, digest_hex: &str, marker: bool) {
    grant["connectionsDocument"] = json!(document);
    grant["connectionsDigest"] = json!({"algorithm": "blake3-256", "value": digest_hex});
    if marker {
        grant["credentialBrokerRefs"] = json!(["cloister/connections/v1"]);
    }
}

/// A grant carrying a connections/v1 vector document, its pinned digest and
/// the marker goes through execution-author unchanged, is signed outside the
/// process, and passes the daemon's grant verification and ADR-0046 S3 check:
/// the run stops only where the daemon looks for a connection broker, which
/// this test's daemon does not have (bead ley-line-open-bdb202).
#[test]
fn an_issuer_signs_a_grant_with_connections_the_daemon_verifies() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let issuer = leyline_envelope::Ed25519RootSigner::from_seed(&[89; 32]);
    let sign = |payload: &Value| {
        let bytes = URL_SAFE_NO_PAD.decode(payload.as_str().unwrap()).unwrap();
        json!({
            "signature_b64": URL_SAFE_NO_PAD.encode(issuer.sign_message(&bytes).to_bytes()),
            "pubkey_b64": URL_SAFE_NO_PAD.encode(issuer.verifying_key().to_bytes()),
        })
    };
    let original_spec = spec_bytes();
    let prepared = author_json(
        "spec",
        &json!({"spec": spec_json(&original_spec), "grantId": GRANT_ID, "replayKey": REPLAY_KEY}),
    );
    let mut evidence = json!({
        "runId": prepared["runId"],
        "roles": ["issuerEvidence", "workloadIdentityEvidence", "actorProvenanceEvidence"],
        "predicateType": "https://rosary.dev/Handoff/v1",
        "predicate": {"dispatchId": "dispatch-connections"}
    });
    let payload = author_json("evidence", &evidence);
    evidence["signature"] = sign(&payload["payload_b64"]);
    let signed = author_json("evidence", &evidence);
    let envelope = signed["envelope"].as_str().unwrap().as_bytes().to_vec();
    let digest = signed["evidence"]["digest"]["value"].as_str().unwrap();

    let (document, connections_digest) = connections_vector();
    let mut unsigned = grant_json(&grant_bytes(
        &original_spec,
        &format!("blake3-256:{digest}"),
        None,
    ));
    unsigned["issuerEvidence"] = signed["evidence"].clone();
    with_connections(&mut unsigned, &document, &connections_digest, true);
    let mut grant = json!({"grant": unsigned});
    let payload = author_json("grant", &grant);
    // The three fields reach the bytes being signed unchanged.
    assert_eq!(payload["grant"]["connectionsDocument"], json!(document));
    assert_eq!(
        payload["grant"]["connectionsDigest"]["value"],
        json!(connections_digest)
    );
    assert_eq!(
        payload["grant"]["credentialBrokerRefs"],
        json!(["cloister/connections/v1"])
    );
    grant["signature"] = sign(&payload["payload_b64"]);
    let signed_grant = author_json("grant", &grant)["grant"].clone();
    assert_eq!(signed_grant["connectionsDocument"], json!(document));

    let host = Host::new();
    let evidence_store = host.path("evidence");
    CasEvidenceStore::open(&evidence_store)
        .unwrap()
        .insert(&envelope)
        .unwrap();
    let trust_key = host.trust_key("issuer.key", &issuer);
    let daemon = host.daemon(&[
        "--trust-key".as_ref(),
        trust_key.as_os_str(),
        "--evidence-store".as_ref(),
        evidence_store.as_os_str(),
    ]);
    let start = |grant: &Value| {
        call(
            &daemon.sock,
            json!({"op": "llo_execution_start", "spec": prepared["spec"], "grant": grant}),
        )
    };
    const PAST_AUTHORIZATION: &str = "this daemon has no connection broker";
    let reply = start(&signed_grant);
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains(PAST_AUTHORIZATION),
        "{reply}"
    );

    // The daemon checks what was signed: one changed byte of the document
    // after signing is refused at the grant signature.
    let mut tampered = signed_grant.clone();
    tampered["connectionsDocument"] = json!(document.replace("30080", "30081"));
    let reply = start(&tampered);
    let error = reply["error"].as_str().unwrap();
    assert!(
        error.contains("RunGrant signature is not by a trusted issuer"),
        "{reply}"
    );
}

/// Each way a grant breaks ADR-0046 S3 is refused by name before
/// execution-author emits any bytes to sign (bead ley-line-open-bdb202).
#[test]
fn execution_author_refuses_a_grant_the_connections_rule_refuses() {
    let (document, digest) = connections_vector();
    let base = grant_json(&grant_bytes(
        &spec_bytes(),
        &format!("blake3-256:{}", "c".repeat(64)),
        None,
    ));
    let refused = |grant: Value, expected: &str| {
        let output = execution_author("grant", &json!({"grant": grant}));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{expected}: accepted");
        assert!(
            output.stdout.is_empty(),
            "{expected}: emitted {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    };

    let mut marker_only = base.clone();
    marker_only["credentialBrokerRefs"] = json!(["cloister/connections/v1"]);
    refused(
        marker_only,
        "RunGrant connections are all-or-nothing: missing connectionsDigest, connectionsDocument",
    );

    let mut fields_only = base.clone();
    with_connections(&mut fields_only, &document, &digest, false);
    refused(
        fields_only,
        "missing credentialBrokerRefs entry cloister/connections/v1",
    );

    let mut mismatch = base.clone();
    with_connections(&mut mismatch, &document, &"d".repeat(64), true);
    refused(mismatch, "but connectionsDigest names blake3-256:");

    // The canonical form is two-space indented (connections/v1 README
    // "Canonical form"); the same document compacted parses but is not it.
    let compact =
        serde_json::to_string(&serde_json::from_str::<Value>(&document).unwrap()).unwrap();
    assert_ne!(compact, document);
    let mut non_canonical = base.clone();
    with_connections(&mut non_canonical, &compact, &digest, true);
    refused(non_canonical, "is not in canonical form");

    // The attach call runs the same check: an S3-invalid grant sent with a
    // signature is refused by name before any signature is read or attached.
    let mut marker_only = base.clone();
    marker_only["credentialBrokerRefs"] = json!(["cloister/connections/v1"]);
    let output = execution_author(
        "grant",
        &json!({"grant": marker_only, "signature": {
            "signature_b64": "A".repeat(86),
            "pubkey_b64": "A".repeat(43),
        }}),
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("RunGrant connections are all-or-nothing"),
        "{stderr}"
    );

    // The control: the same grant with all three, well formed, is accepted.
    let mut whole = base.clone();
    with_connections(&mut whole, &document, &digest, true);
    assert!(author_json("grant", &json!({"grant": whole}))["payload_b64"].is_string());
}

/// `--persistent-state-root` meets the rule `backend.microVm.persistentStateRoot`
/// meets at the host check: a root that overlaps the CAS root or the run root
/// (here through a symlinked spelling), or that another user could write, is
/// refused at start, before the daemon binds anything (bead
/// ley-line-open-94af9f).
#[test]
fn a_persistent_state_root_flag_is_held_to_the_deployment_rule() {
    use std::os::unix::fs::PermissionsExt;

    let host = Host::new();
    for dir in ["cas", "runs", "home"] {
        std::fs::create_dir_all(host.path(dir)).unwrap();
    }
    std::fs::write(host.path("worker"), b"").unwrap();
    std::fs::write(host.path("catalog.json"), br#"{"entries":[]}"#).unwrap();
    std::os::unix::fs::symlink(host.path("cas"), host.path("cas-alias")).unwrap();
    let shared = host.path("shared-state");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::set_permissions(host.path("cas"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(host.path("runs"), std::fs::Permissions::from_mode(0o700)).unwrap();

    let refusal = |root: &std::path::Path| {
        let output = Command::new(env!("CARGO_BIN_EXE_leyline"))
            .arg("execution-daemon")
            .arg("--backend")
            .arg("micro-vm")
            .arg("--arena")
            .arg(host.path("daemon.arena"))
            .arg("--control")
            .arg(host.path("daemon.ctrl"))
            .arg("--cas-root")
            .arg(host.path("cas"))
            .arg("--run-root")
            .arg(host.path("runs"))
            .arg("--worker")
            .arg(host.path("worker"))
            .arg("--catalog")
            .arg(host.path("catalog.json"))
            .arg("--allow-unverified-evidence")
            .arg("--persistent-state-root")
            .arg(root)
            .env("HOME", host.path("home"))
            .stdin(Stdio::null())
            .output()
            .expect("run leyline execution-daemon");
        assert!(!output.status.success(), "{}: started", root.display());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let error = refusal(&host.path("cas-alias"));
    assert!(error.contains("overlaps the CAS root"), "{error}");
    let error = refusal(&host.path("runs"));
    assert!(error.contains("overlaps the run root"), "{error}");
    let error = refusal(&shared);
    assert!(error.contains("writable by no one else"), "{error}");
    let error = refusal(&host.path("absent"));
    assert!(error.contains("cannot resolve the state root"), "{error}");
}
