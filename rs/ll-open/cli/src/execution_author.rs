//! JSON entry points for issuers that run outside Rust.

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use capnp::introspect::{Introspect, TypeVariant};
use capnp::message::Builder;
use capnp::schema::StructSchema;
use clap::Subcommand;
use leyline_core::ContentAddressed;
use leyline_envelope::{PAYLOAD_TYPE, Statement, Subject, UnsignedStatement, VerifyingKey, pae};
use leyline_public_schema::execution_capnp;
use leyline_runtime::{
    CatalogResolver,
    authorization::{
        EXECUTION_SCHEMA_VERSION, EvidenceField, GRANT_SIGNATURE_PAYLOAD_TYPE, canonical_digest,
        derive_run_id, grant_signing_bytes,
    },
    cas_evidence::TrustKey,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Subcommand)]
pub enum Action {
    /// Encode a RunSpec and derive its digest and run ID.
    Spec,
    /// Prepare or attach a detached RunGrant signature.
    Grant,
    /// Prepare or attach a detached signature to run-bound evidence.
    Evidence,
    /// Validate a daemon catalog and return it as JSON.
    Catalog,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SpecInput {
    spec: Value,
    grant_id: String,
    replay_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantInput {
    grant: Value,
    signature: Option<DetachedSignature>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EvidenceInput {
    run_id: String,
    roles: Vec<EvidenceRole>,
    predicate_type: String,
    predicate: Value,
    signature: Option<DetachedSignature>,
}

#[derive(Deserialize, Clone, Copy)]
enum EvidenceRole {
    #[serde(rename = "issuerEvidence")]
    Issuer,
    #[serde(rename = "workloadIdentityEvidence")]
    WorkloadIdentity,
    #[serde(rename = "actorProvenanceEvidence")]
    ActorProvenance,
}

impl From<EvidenceRole> for EvidenceField {
    fn from(role: EvidenceRole) -> Self {
        match role {
            EvidenceRole::Issuer => Self::Issuer,
            EvidenceRole::WorkloadIdentity => Self::WorkloadIdentity,
            EvidenceRole::ActorProvenance => Self::ActorProvenance,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetachedSignature {
    signature_b64: String,
    pubkey_b64: String,
}

impl DetachedSignature {
    fn decode(&self) -> Result<([u8; 64], VerifyingKey)> {
        let signature = URL_SAFE_NO_PAD
            .decode(&self.signature_b64)
            .context("decode signature_b64")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("signature_b64 must encode 64 bytes"))?;
        let key = URL_SAFE_NO_PAD
            .decode(&self.pubkey_b64)
            .context("decode pubkey_b64")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("pubkey_b64 must encode 32 bytes"))?;
        let key = VerifyingKey::from_bytes(&key).context("decode Ed25519 public key")?;
        ensure!(!key.is_weak(), "weak Ed25519 public key");
        Ok((signature, key))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogInput {
    catalog: Value,
    #[serde(default)]
    serves_workspace: bool,
}

pub fn run(action: Action) -> Result<()> {
    let out = match action {
        Action::Spec => spec(read_input()?)?,
        Action::Grant => grant(read_input()?)?,
        Action::Evidence => evidence(read_input()?)?,
        Action::Catalog => catalog(read_input()?)?,
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &out).context("write authoring response")?;
    use std::io::Write as _;
    writeln!(stdout)?;
    Ok(())
}

fn read_input<T: DeserializeOwned>() -> Result<T> {
    serde_json::from_reader(std::io::stdin().lock()).context("read authoring request from stdin")
}

/// Refuse a JSON key the execution/v1 struct does not define, naming its path.
///
/// `capnp_json` skips unknown keys, so a misspelled field would encode as
/// its default and the issuer would sign bytes other than the ones it wrote
/// (bead ley-line-open-7c72ef). The daemon keeps its carrier tolerance; the
/// authoring path is where a caller decides what to sign, so it is strict.
/// execution.capnp carries no `$Json.name`, so a JSON key is its field name.
fn refuse_unknown_keys(value: &Value, schema: StructSchema, path: &str) -> Result<()> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    let fields = schema.get_fields()?;
    for (key, child) in object {
        let field = fields
            .iter()
            .find(|field| {
                field
                    .get_proto()
                    .get_name()
                    .ok()
                    .and_then(|n| n.to_str().ok())
                    == Some(key)
            })
            .ok_or_else(|| anyhow::anyhow!("{path}.{key} is not an execution/v1 field"))?;
        refuse_unknown_keys_in(child, field.get_type(), &format!("{path}.{key}"))?;
    }
    Ok(())
}

fn refuse_unknown_keys_in(value: &Value, ty: capnp::introspect::Type, path: &str) -> Result<()> {
    match ty.which() {
        TypeVariant::Struct(raw) => refuse_unknown_keys(value, raw.into(), path),
        TypeVariant::List(element) => {
            for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                refuse_unknown_keys_in(item, element, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn struct_schema<T: Introspect>() -> StructSchema {
    match T::introspect().which() {
        TypeVariant::Struct(raw) => raw.into(),
        _ => unreachable!("generated execution/v1 roots are structs"),
    }
}

/// Both guards the authoring path runs before encoding: the transport's own
/// named refusal of retired limit keys, then every other unknown key.
fn refuse_unknown_input(object: &str, value: &Value, schema: StructSchema) -> Result<()> {
    leyline_runtime::transport::refuse_unknown_limit_keys(&json!({ object: value }).to_string())?;
    refuse_unknown_keys(value, schema, object)
}

fn spec(input: SpecInput) -> Result<Value> {
    ensure!(!input.grant_id.is_empty(), "grantId is required");
    ensure!(!input.replay_key.is_empty(), "replayKey is required");
    refuse_unknown_input(
        "spec",
        &input.spec,
        struct_schema::<execution_capnp::run_spec::Owned>(),
    )?;
    let mut message = Builder::new_default();
    let mut spec = message.init_root::<execution_capnp::run_spec::Builder<'_>>();
    capnp_json::from_json(&input.spec.to_string(), spec.reborrow()).context("encode RunSpec")?;
    let spec = spec.into_reader();
    ensure!(
        spec.get_schema_version()?.to_str()? == EXECUTION_SCHEMA_VERSION,
        "unsupported RunSpec.schemaVersion"
    );
    let wire = capnp_json::to_json(spec)?;
    let bytes = capnp::serialize::write_message_to_words(&message);
    let digest = canonical_digest(&bytes)?;
    Ok(json!({
        "spec": serde_json::from_str::<Value>(&wire)?,
        "runSpecDigest": digest_ref(&digest),
        "runId": derive_run_id(&digest, &input.grant_id, &input.replay_key),
    }))
}

fn grant(input: GrantInput) -> Result<Value> {
    refuse_unknown_input(
        "grant",
        &input.grant,
        struct_schema::<execution_capnp::run_grant::Owned>(),
    )?;
    let mut message = Builder::new_default();
    let mut grant = message.init_root::<execution_capnp::run_grant::Builder<'_>>();
    capnp_json::from_json(&input.grant.to_string(), grant.reborrow()).context("encode RunGrant")?;
    ensure!(
        !grant.has_signature(),
        "send the external signature outside grant, in signature"
    );
    // The grant as the daemon will decode it, returned beside the bytes to
    // sign so the issuer can see exactly what the signature covers.
    let decoded = capnp_json::to_json(grant.into_reader())?;
    let bytes = capnp::serialize::write_message_to_words(&message);
    let signable = grant_signing_bytes(&bytes)?;
    let Some(external) = input.signature else {
        let mut request = signing_request(GRANT_SIGNATURE_PAYLOAD_TYPE, &signable);
        request["grant"] = serde_json::from_str(&decoded)?;
        return Ok(request);
    };
    let (signature, key) = external.decode()?;
    ensure!(
        leyline_envelope::verify_payload(GRANT_SIGNATURE_PAYLOAD_TYPE, &signable, &signature, &key),
        "RunGrant signature does not verify"
    );
    let mut grant = message.get_root::<execution_capnp::run_grant::Builder<'_>>()?;
    let mut signed = grant.reborrow().init_signature();
    signed.set_algorithm("ed25519");
    signed.set_key_id(&TrustKey::new(key).kid);
    signed.set_value(&signature);
    let wire = capnp_json::to_json(grant.into_reader())?;
    Ok(json!({"grant": serde_json::from_str::<Value>(&wire)?}))
}

fn evidence(input: EvidenceInput) -> Result<Value> {
    let Some(run_digest) = input.run_id.strip_prefix("run-") else {
        bail!("runId must be run- followed by 64 lowercase hex characters");
    };
    ensure!(
        run_digest.len() == 64
            && run_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "runId must be run- followed by 64 lowercase hex characters"
    );
    ensure!(!input.roles.is_empty(), "supply at least one evidence role");
    ensure!(
        !input.predicate_type.is_empty(),
        "predicateType is required"
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut subjects = Vec::with_capacity(input.roles.len());
    for role in input.roles {
        let role = EvidenceField::from(role);
        ensure!(seen.insert(role), "duplicate evidence role {role}");
        subjects.push(Subject::with_digest(role.as_str(), "blake3", &input.run_id));
    }
    let statement = UnsignedStatement::from(Statement::new(
        subjects,
        input.predicate_type,
        input.predicate,
    ));
    let Some(external) = input.signature else {
        return Ok(signing_request(PAYLOAD_TYPE, &statement.to_json_vec()));
    };
    let (signature, key) = external.decode()?;
    let bytes = statement.with_signature(&signature, &key)?.to_json_vec();
    let digest = bytes.as_slice().hash().to_string();
    Ok(json!({
        "envelope": String::from_utf8(bytes)?,
        "evidence": {
            "mediaType": PAYLOAD_TYPE,
            "digest": {"algorithm": "blake3-256", "value": digest}
        }
    }))
}

fn catalog(input: CatalogInput) -> Result<Value> {
    let bytes = serde_json::to_vec(&input.catalog)?;
    if input.serves_workspace {
        CatalogResolver::from_json_with_served_workspace(&bytes)?;
    } else {
        CatalogResolver::from_json(&bytes)?;
    }
    Ok(input.catalog)
}

fn signing_request(payload_type: &str, payload: &[u8]) -> Value {
    json!({"payload_b64": URL_SAFE_NO_PAD.encode(pae(payload_type, payload))})
}

fn digest_ref(digest: &str) -> Value {
    let (algorithm, value) = digest.split_once(':').expect("algorithm-tagged digest");
    json!({"algorithm": algorithm, "value": value})
}
