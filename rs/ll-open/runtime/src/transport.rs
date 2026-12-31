//! JSON adapters over the generated execution/v1 Cap'n Proto surface.
//!
//! These functions are intentionally small: decode the generated input,
//! invoke [`ExecutionService`], and encode the generated output. UDS, CLI,
//! and MCP callers can therefore share this adapter without duplicating
//! authorization or lifecycle state.

use capnp::message::{Builder, HeapAllocator};
use leyline_public_schema::execution_capnp;

use crate::authorization::AuthorizationPolicy;
use crate::{ExecutionError, ExecutionResolver, ExecutionService, RunState};

/// The capability a daemon advertises for the `ResourceLimits` layout it
/// decodes (ADR-0035, "OCI resources on execution/v1").
///
/// `cloister/execution/v1` names the contract, and it did not change when
/// `ResourceLimits` was replaced in place, so it cannot tell a client which
/// layout the daemon reads. A daemon that predates the OCI layout reads an
/// OCI-shaped `ResourceLimits` as its own four words — `memory`, `cpu` and
/// `pids` vanish — and advertises no such entry. A client MUST find this name
/// at [`RESOURCE_LIMITS_REVISION`] in `llo_execution_capabilities` before it
/// sends `start`.
pub const RESOURCE_LIMITS_CAPABILITY: &str = "cloister/execution/v1/resource-limits";

/// The `ResourceLimits` layout revision: `1` was `{wallTimeMs, memoryBytes,
/// cpuMillis, outputBytes}` (never advertised), `2` is the OCI layout.
pub const RESOURCE_LIMITS_REVISION: &str = "2";

/// The capability a daemon advertises when it enforces
/// `WorkspaceGrant.writeScope` (bead `ley-line-open-483134`).
///
/// The field is additive, so a daemon that predates it decodes a scoped
/// grant, ignores the scope, and lets `mutate` write anywhere in the
/// workspace; nothing in its replies says so. It advertises no such entry.
/// An issuer MUST find this name at [`WORKSPACE_WRITE_SCOPE_REVISION`] in
/// `llo_execution_capabilities` before it issues a grant whose `writeScope`
/// is narrower than the whole workspace, and refuse to issue one otherwise.
pub const WORKSPACE_WRITE_SCOPE_CAPABILITY: &str = "cloister/execution/v1/workspace-write-scope";

/// The `writeScope` grammar revision: `1` is exact paths, `/`-terminated
/// directory trees, and `/` alone for the whole workspace.
pub const WORKSPACE_WRITE_SCOPE_REVISION: &str = "1";

/// The capability a daemon advertises when it serves a grant's connections
/// (ADR-0046 S3, "Capability discovery"): it reads `connectionsDigest @16`
/// and `connectionsDocument @17` and has a broker. A daemon without a broker
/// advertises no such entry and refuses such a grant by name. A client MUST
/// find this name at [`CONNECTIONS_REVISION`] in `llo_execution_capabilities`
/// before it sends a grant with connections.
pub const CONNECTIONS_CAPABILITY: &str = crate::ConnectionsCapability::NAME;

/// The connections extension's layout revision.
pub const CONNECTIONS_REVISION: &str = crate::ConnectionsCapability::REVISION;

pub fn capabilities_json<B: crate::Backend>(
    service: &ExecutionService<B>,
) -> Result<String, ExecutionError> {
    let mut message = Builder::new_default();
    let mut output = message.init_root::<execution_capnp::capabilities_output::Builder<'_>>();
    let capabilities = service.capabilities();
    // Advertise only backends actually owned by this service. A placeholder
    // native entry would make capability discovery lie to Cloister.
    // The connections entry is the service's own answer to "do you have a
    // broker", so the two cannot disagree: absent without one.
    let connections = service.connections();
    let mut entries = output
        .reborrow()
        .init_capabilities(4 + u32::from(connections.is_some()));
    if let Some(connections) = &connections {
        entries.reborrow().get(4).set_name(CONNECTIONS_CAPABILITY);
        entries.reborrow().get(4).set_version(&connections.version);
    }
    entries
        .reborrow()
        .get(3)
        .set_name(WORKSPACE_WRITE_SCOPE_CAPABILITY);
    entries
        .reborrow()
        .get(3)
        .set_version(WORKSPACE_WRITE_SCOPE_REVISION);
    entries
        .reborrow()
        .get(2)
        .set_name(RESOURCE_LIMITS_CAPABILITY);
    entries
        .reborrow()
        .get(2)
        .set_version(RESOURCE_LIMITS_REVISION);
    entries.reborrow().get(0).set_name("cloister/execution/v1");
    entries.reborrow().get(0).set_version("v1");
    let backend_name = match capabilities.backend_class {
        crate::BackendClass::Native => "backend/native",
        crate::BackendClass::MicroVm => "backend/microvm",
    };
    entries.reborrow().get(1).set_name(backend_name);
    entries
        .reborrow()
        .get(1)
        .set_version(if capabilities.available {
            &capabilities.backend_id
        } else {
            "unavailable"
        });
    encode_capabilities(message)
}

pub fn start_json<B: crate::Backend, R: ExecutionResolver>(
    service: &ExecutionService<B>,
    input_json: &str,
    policy: &AuthorizationPolicy,
    resolver: &R,
) -> Result<String, ExecutionError> {
    start_json_with_verifier(
        service,
        input_json,
        policy,
        resolver,
        &crate::RejectUnverifiedEvidence,
    )
}

/// Refuse a `requestedLimits` or grant `limits` object carrying a key
/// `ResourceLimits` does not define, naming it.
///
/// `capnp_json` skips unknown keys. For most of the contract that is ordinary
/// carrier tolerance, but a ceiling is the one place it fails open: an
/// old-shape `{"memoryBytes": …, "cpuMillis": …}` (execution/v1 before
/// ADR-0035's OCI amendment) would decode to "no ceiling" and run with none.
/// The removed keys are named with their replacements so the refusal says how
/// to fix the request.
fn refuse_unknown_limit_keys(input_json: &str) -> Result<(), ExecutionError> {
    const LIMIT_KEYS: [&str; 5] = ["wallTimeMs", "outputBytes", "memory", "cpu", "pids"];
    const NESTED_KEYS: [(&str, &[&str]); 3] = [
        ("memory", &["limit"]),
        ("cpu", &["quota", "period"]),
        ("pids", &["limit"]),
    ];
    let Ok(value) = serde_json::from_str::<serde_json::Value>(input_json) else {
        // Malformed JSON is capnp_json's to report, with its own message.
        return Ok(());
    };
    for (object, field, path) in [
        ("spec", "requestedLimits", "spec.requestedLimits"),
        ("grant", "limits", "grant.limits"),
    ] {
        let Some(limits) = value.get(object).and_then(|o| o.get(field)) else {
            continue;
        };
        let Some(limits) = limits.as_object() else {
            continue;
        };
        for key in limits.keys() {
            if !LIMIT_KEYS.contains(&key.as_str()) {
                let replacement = match key.as_str() {
                    "memoryBytes" => "; it was replaced by memory.limit",
                    "cpuMillis" => "; it was replaced by cpu.quota and cpu.period",
                    _ => "",
                };
                return Err(ExecutionError::invalid(format!(
                    "{path}.{key} is not an execution/v1 ResourceLimits field{replacement}"
                )));
            }
        }
        for (nested, allowed) in NESTED_KEYS {
            let Some(inner) = limits.get(nested).and_then(|v| v.as_object()) else {
                continue;
            };
            if let Some(key) = inner.keys().find(|key| !allowed.contains(&key.as_str())) {
                return Err(ExecutionError::invalid(format!(
                    "{path}.{nested}.{key} is not an execution/v1 ResourceLimits field"
                )));
            }
        }
    }
    Ok(())
}

/// Refuse any key of `value` that the execution/v1 struct `T` does not
/// define, recursively, naming its path from `object`; the retired limit
/// keys get [`refuse_unknown_limit_keys`]'s named replacements first.
///
/// `capnp_json` skips unknown keys, so a misspelled field encodes as its
/// default. Where a caller is about to sign the encoding, that is a field
/// silently removed from what it signs (bead ley-line-open-7c72ef), so
/// `leyline execution-author` runs this before it encodes. The daemon's
/// start path keeps its carrier tolerance and refuses only the limit keys,
/// whose absence would fail open. execution.capnp carries no `$Json.name`
/// and no unions, so a JSON key is its field name.
pub fn refuse_unknown_execution_keys<T: capnp::introspect::Introspect>(
    object: &str,
    value: &serde_json::Value,
) -> Result<(), ExecutionError> {
    refuse_unknown_limit_keys(&serde_json::json!({ object: value }).to_string())?;
    match T::introspect().which() {
        capnp::introspect::TypeVariant::Struct(raw) => {
            refuse_unknown_keys(value, raw.into(), object)
        }
        _ => Err(ExecutionError::invalid(format!(
            "{object} is not an execution/v1 struct"
        ))),
    }
}

fn refuse_unknown_keys(
    value: &serde_json::Value,
    schema: capnp::schema::StructSchema,
    path: &str,
) -> Result<(), ExecutionError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    let fields = schema
        .get_fields()
        .map_err(|error| ExecutionError::invalid(format!("{path}: schema: {error}")))?;
    for (key, child) in object {
        let field = fields
            .iter()
            .find(|field| {
                field
                    .get_proto()
                    .get_name()
                    .ok()
                    .and_then(|name| name.to_str().ok())
                    == Some(key)
            })
            .ok_or_else(|| {
                ExecutionError::invalid(format!("{path}.{key} is not an execution/v1 field"))
            })?;
        refuse_unknown_keys_in(child, field.get_type(), &format!("{path}.{key}"))?;
    }
    Ok(())
}

fn refuse_unknown_keys_in(
    value: &serde_json::Value,
    ty: capnp::introspect::Type,
    path: &str,
) -> Result<(), ExecutionError> {
    match ty.which() {
        capnp::introspect::TypeVariant::Struct(raw) => refuse_unknown_keys(value, raw.into(), path),
        capnp::introspect::TypeVariant::List(element) => {
            for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                refuse_unknown_keys_in(item, element, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn start_json_with_verifier<B: crate::Backend, R: ExecutionResolver>(
    service: &ExecutionService<B>,
    input_json: &str,
    policy: &AuthorizationPolicy,
    resolver: &R,
    verifier: &dyn crate::EvidenceVerifier,
) -> Result<String, ExecutionError> {
    refuse_unknown_limit_keys(input_json)?;
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::start_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution start input: {error}"))
    })?;

    let spec = input_message
        .get_root_as_reader::<execution_capnp::start_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid start input root: {error}")))?
        .get_spec()
        .map_err(|error| ExecutionError::invalid(format!("invalid start spec: {error}")))?;
    let grant = input_message
        .get_root_as_reader::<execution_capnp::start_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid start input root: {error}")))?
        .get_grant()
        .map_err(|error| ExecutionError::invalid(format!("invalid start grant: {error}")))?;
    let spec_bytes = serialize_root::<execution_capnp::run_spec::Owned>(spec)?;
    let grant_bytes = serialize_root::<execution_capnp::run_grant::Owned>(grant)?;
    let record = service.start_authorized_with_verifier(
        &spec_bytes,
        &grant_bytes,
        policy,
        resolver,
        verifier,
    )?;

    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::start_output::Builder<'_>>();
    output.set_run_id(&record.run_id);
    output.set_state(match record.state {
        RunState::Accepted => execution_capnp::RunState::Accepted,
        RunState::Provisioning => execution_capnp::RunState::Provisioning,
        RunState::Ready => execution_capnp::RunState::Ready,
        RunState::Running => execution_capnp::RunState::Running,
        RunState::Succeeded => execution_capnp::RunState::Succeeded,
        RunState::Failed => execution_capnp::RunState::Failed,
        RunState::Cancelled => execution_capnp::RunState::Cancelled,
        RunState::Cleaning => execution_capnp::RunState::Cleaning,
        RunState::Cleaned => execution_capnp::RunState::Cleaned,
    });
    encode_start(output_message)
}

pub fn provision_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::provision_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution provision input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::provision_input::Reader<'_>>()
        .map_err(|error| {
            ExecutionError::invalid(format!("invalid provision input root: {error}"))
        })?;
    let backend_class = match input.get_backend_class().map_err(|error| {
        ExecutionError::invalid(format!("invalid provision backendClass: {error}"))
    })? {
        execution_capnp::BackendClass::Native => crate::BackendClass::Native,
        execution_capnp::BackendClass::MicroVm => crate::BackendClass::MicroVm,
    };
    let idempotency_key = input
        .get_idempotency_key()
        .map_err(|error| {
            ExecutionError::invalid(format!("invalid provision idempotencyKey: {error}"))
        })?
        .to_str()
        .map_err(|error| {
            ExecutionError::invalid(format!("provision idempotencyKey is not UTF-8: {error}"))
        })?;
    let capabilities = service.provision(backend_class, idempotency_key)?;
    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::provision_output::Builder<'_>>();
    output.set_provisioned(true);
    output.set_backend_id(&capabilities.backend_id);
    // Always set, empty without storage: the generated schema requires it.
    let cas_root = service.provisioned_cas_root().unwrap_or_default();
    output.set_cas_root(cas_root.to_str().ok_or_else(|| {
        ExecutionError::backend(format!("the CAS root {} is not UTF-8", cas_root.display()))
    })?);
    encode_provision(output_message)
}

pub fn status_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::status_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution status input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::status_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid status input root: {error}")))?;
    let run_id = input
        .get_run_id()
        .map_err(|error| ExecutionError::invalid(format!("invalid status runId: {error}")))?
        .to_str()
        .map_err(|error| ExecutionError::invalid(format!("status runId is not UTF-8: {error}")))?;

    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::status_output::Builder<'_>>();
    let capabilities = service.capabilities();
    output.set_provisioned(service.is_provisioned());
    output.set_backend(&capabilities.backend_id);
    if !run_id.is_empty() {
        // The state and the event that reached it, from one read.
        let run = service.inspect(run_id, 0)?;
        output.set_run_id(&run.run_id);
        output.set_state(to_schema_state(run.state));
        output.set_last_event(run.events.last().map_or(0, |event| event.sequence));
    } else {
        // Set, though empty: the generated schema requires it.
        output.set_run_id("");
        output.set_state(execution_capnp::RunState::Accepted);
    }
    encode_status(output_message)
}

pub fn cancel_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::cancel_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution cancel input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::cancel_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid cancel input root: {error}")))?;
    let run_id = input
        .get_run_id()
        .map_err(|error| ExecutionError::invalid(format!("invalid cancel runId: {error}")))?
        .to_str()
        .map_err(|error| ExecutionError::invalid(format!("cancel runId is not UTF-8: {error}")))?;
    let record = service.cancel(run_id)?;
    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::cancel_output::Builder<'_>>();
    output.set_run_id(&record.run_id);
    output.set_state(to_schema_state(record.state));
    encode_cancel(output_message)
}

pub fn inspect_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::inspect_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution inspect input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::inspect_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid inspect input root: {error}")))?;
    let run_id = input
        .get_run_id()
        .map_err(|error| ExecutionError::invalid(format!("invalid inspect runId: {error}")))?
        .to_str()
        .map_err(|error| ExecutionError::invalid(format!("inspect runId is not UTF-8: {error}")))?;
    let after_sequence = input.get_after_sequence();
    let inspection = service.inspect(run_id, after_sequence)?;

    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::inspect_output::Builder<'_>>();
    output.set_run_id(&inspection.run_id);
    output.set_state(to_schema_state(inspection.state));
    let mut events = output
        .reborrow()
        .init_events(inspection.events.len() as u32);
    for (index, event) in inspection.events.iter().enumerate() {
        let mut entry = events.reborrow().get(index as u32);
        entry.set_sequence(event.sequence);
        entry.set_run_id(&inspection.run_id);
        entry.set_state(to_schema_state(event.state));
        entry.set_timestamp_ms(event.timestamp_ms);
        if let Some(detail_digest) = &event.detail_digest {
            set_digest(entry.init_detail_digest(), detail_digest)?;
        }
    }
    encode_inspect(output_message)
}

pub fn collect_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::collect_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution collect input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::collect_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid collect input root: {error}")))?;
    let run_id = input
        .get_run_id()
        .map_err(|error| ExecutionError::invalid(format!("invalid collect runId: {error}")))?
        .to_str()
        .map_err(|error| ExecutionError::invalid(format!("collect runId is not UTF-8: {error}")))?;
    let receipt_data = service.collect(run_id)?;
    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::collect_output::Builder<'_>>();
    let mut receipt = output.reborrow().init_receipt();
    receipt.set_schema_version("cloister/execution/v1");
    receipt.set_run_id(&receipt_data.run_id);
    receipt.set_terminal_state(to_schema_state(receipt_data.terminal_state));
    set_digest(
        receipt.reborrow().init_event_log_root(),
        &receipt_data.event_log_root,
    )?;
    set_digest(
        receipt.reborrow().init_run_spec_digest(),
        &receipt_data.context.run_spec_digest,
    )?;
    set_digest(
        receipt.reborrow().init_run_grant_digest(),
        &receipt_data.context.run_grant_digest,
    )?;
    set_digest(
        receipt.reborrow().init_confinement_digest(),
        &receipt_data.context.confinement_digest,
    )?;
    set_evidence(
        receipt.reborrow().init_workload_identity_evidence(),
        &receipt_data.context.workload_identity_evidence,
    )?;
    set_evidence(
        receipt.reborrow().init_actor_provenance_evidence(),
        &receipt_data.context.actor_provenance_evidence,
    )?;
    let mut backend = receipt.reborrow().init_backend();
    backend.set_backend_class(to_schema_backend(receipt_data.context.backend_class));
    backend.set_backend_id(&receipt_data.backend_id);
    {
        // ADR-0035 §3: the ceiling's meaning is the mechanism, so the receipt
        // records which layer applied each one rather than only the number.
        let mut enforced = backend.reborrow().init_enforced();
        let crate::EnforcedCeilings {
            wall_time,
            output_bytes,
            memory,
            cpu,
            pids,
        } = receipt_data.enforced;
        enforced.set_wall_time(to_schema_mechanism(wall_time));
        enforced.set_output_bytes(to_schema_mechanism(output_bytes));
        enforced.set_memory(to_schema_mechanism(memory));
        enforced.set_cpu(to_schema_mechanism(cpu));
        enforced.set_pids(to_schema_mechanism(pids));
    }
    // The backend evidence document: the backend, and every channel its
    // worker held beyond the confinement manifest (the workspace share).
    // The event log already has its own field, `eventLogRoot`.
    let mut evidence = backend.reborrow().init_evidence();
    evidence.set_media_type(crate::BackendEvidenceDocument::MEDIA_TYPE);
    set_digest(
        evidence.init_digest(),
        &receipt_data.backend_evidence.digest(),
    )?;
    let mut roots = receipt
        .reborrow()
        .init_input_roots(receipt_data.context.input_roots.len() as u32);
    for (index, root) in receipt_data.context.input_roots.iter().enumerate() {
        set_digest(roots.reborrow().get(index as u32), root)?;
    }
    // A spec that declares an output is refused, so there is none to list; the
    // generated schema requires both lists all the same.
    receipt.reborrow().init_outputs(0);
    let mut usage = receipt.reborrow().init_usage();
    usage.set_wall_time_ms(
        receipt_data
            .completed_at_unix_ms
            .saturating_sub(receipt_data.started_at_unix_ms),
    );
    receipt.set_started_at_unix_ms(receipt_data.started_at_unix_ms);
    receipt.set_completed_at_unix_ms(receipt_data.completed_at_unix_ms);
    // ADR-0046 S8: written only for a run with connections, so a receipt
    // without them keeps the bytes a pre-connections reader expects.
    if let Some(outcome) = &receipt_data.connections {
        set_digest(
            receipt.reborrow().init_connections_digest(),
            &outcome.digest,
        )?;
        let mut connections = receipt
            .reborrow()
            .init_connections(outcome.connections.len() as u32);
        for (index, summary) in outcome.connections.iter().enumerate() {
            let mut entry = connections.reborrow().get(index as u32);
            entry.set_name(&summary.name);
            entry.set_target(&summary.target);
            entry.set_accepted(summary.accepted);
            entry.set_dialed(summary.dialed);
            entry.set_refused(summary.refused);
            entry.set_foreign_peers(summary.foreign_peers);
            entry.set_complete(summary.complete);
            entry.set_bytes_to_target(summary.bytes_to_target);
            entry.set_bytes_from_target(summary.bytes_from_target);
        }
    }
    output.init_outputs(0);
    encode_collect(output_message)
}

pub fn cleanup_json<B: crate::Backend>(
    service: &ExecutionService<B>,
    input_json: &str,
) -> Result<String, ExecutionError> {
    let mut input_message = Builder::new_default();
    let input = input_message.init_root::<execution_capnp::cleanup_input::Builder<'_>>();
    capnp_json::from_json(input_json, input).map_err(|error| {
        ExecutionError::invalid(format!("invalid execution cleanup input: {error}"))
    })?;
    let input = input_message
        .get_root_as_reader::<execution_capnp::cleanup_input::Reader<'_>>()
        .map_err(|error| ExecutionError::invalid(format!("invalid cleanup input root: {error}")))?;
    let run_id = input
        .get_run_id()
        .map_err(|error| ExecutionError::invalid(format!("invalid cleanup runId: {error}")))?
        .to_str()
        .map_err(|error| ExecutionError::invalid(format!("cleanup runId is not UTF-8: {error}")))?;
    let record = service.cleanup(run_id)?;
    let mut output_message = Builder::new_default();
    let mut output = output_message.init_root::<execution_capnp::cleanup_output::Builder<'_>>();
    output.set_run_id(&record.run_id);
    output.set_state(to_schema_state(record.state));
    encode_cleanup(output_message)
}

fn serialize_root<T: capnp::traits::Owned>(
    reader: T::Reader<'_>,
) -> Result<Vec<u8>, ExecutionError> {
    let mut message = Builder::new_default();
    message
        .set_root(reader)
        .map_err(|error| ExecutionError::invalid(format!("copy schema message: {error}")))?;
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message)
        .map_err(|error| ExecutionError::invalid(format!("serialize schema message: {error}")))?;
    Ok(bytes)
}

fn encode_capabilities(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::capabilities_output::Reader<'_>>()
        .map_err(|error| {
            ExecutionError::internal(format!("read capabilities response: {error}"))
        })?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode capabilities response: {error}")))
}

fn encode_start(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::start_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read start response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode start response: {error}")))
}

fn encode_provision(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::provision_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read provision response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode provision response: {error}")))
}

fn encode_status(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::status_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read status response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode status response: {error}")))
}

fn encode_cancel(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::cancel_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read cancel response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode execution response: {error}")))
}

fn encode_inspect(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::inspect_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read inspect response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode inspect response: {error}")))
}

fn encode_collect(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::collect_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read collect response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode collect response: {error}")))
}

fn encode_cleanup(message: Builder<HeapAllocator>) -> Result<String, ExecutionError> {
    let reader = message
        .get_root_as_reader::<execution_capnp::cleanup_output::Reader<'_>>()
        .map_err(|error| ExecutionError::internal(format!("read cleanup response: {error}")))?;
    capnp_json::to_json(reader)
        .map_err(|error| ExecutionError::internal(format!("encode cleanup response: {error}")))
}

fn to_schema_state(state: RunState) -> execution_capnp::RunState {
    match state {
        RunState::Accepted => execution_capnp::RunState::Accepted,
        RunState::Provisioning => execution_capnp::RunState::Provisioning,
        RunState::Ready => execution_capnp::RunState::Ready,
        RunState::Running => execution_capnp::RunState::Running,
        RunState::Succeeded => execution_capnp::RunState::Succeeded,
        RunState::Failed => execution_capnp::RunState::Failed,
        RunState::Cancelled => execution_capnp::RunState::Cancelled,
        RunState::Cleaning => execution_capnp::RunState::Cleaning,
        RunState::Cleaned => execution_capnp::RunState::Cleaned,
    }
}

fn to_schema_backend(class: crate::BackendClass) -> execution_capnp::BackendClass {
    match class {
        crate::BackendClass::Native => execution_capnp::BackendClass::Native,
        crate::BackendClass::MicroVm => execution_capnp::BackendClass::MicroVm,
    }
}

fn to_schema_mechanism(mechanism: crate::CeilingMechanism) -> execution_capnp::CeilingMechanism {
    match mechanism {
        crate::CeilingMechanism::Unenforced => execution_capnp::CeilingMechanism::Unenforced,
        crate::CeilingMechanism::Supervisor => execution_capnp::CeilingMechanism::Supervisor,
        crate::CeilingMechanism::Hypervisor => execution_capnp::CeilingMechanism::Hypervisor,
        crate::CeilingMechanism::Cgroup => execution_capnp::CeilingMechanism::Cgroup,
    }
}

fn set_evidence(
    mut builder: execution_capnp::evidence_ref::Builder<'_>,
    evidence: &crate::EvidenceRef,
) -> Result<(), ExecutionError> {
    builder.set_media_type(&evidence.media_type);
    set_digest(builder.init_digest(), &evidence.digest)
}

fn set_digest(
    mut builder: execution_capnp::digest_ref::Builder<'_>,
    value: &str,
) -> Result<(), ExecutionError> {
    let (algorithm, value) = value.split_once(':').ok_or_else(|| {
        ExecutionError::internal("receipt digest is missing its algorithm prefix")
    })?;
    builder.set_algorithm(algorithm);
    builder.set_value(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type Spec = execution_capnp::run_spec::Owned;

    fn spec() -> serde_json::Value {
        json!({
            "schemaVersion": "cloister/execution/v1",
            "executable": {
                "digest": {"algorithm": "blake3-256", "value": "a".repeat(64)},
                "mediaType": "application/octet-stream"
            },
            "arguments": ["--flag"],
            "workspaceInputs": [
                {"name": "repo", "graphRoot": {"algorithm": "blake3-256", "value": "b".repeat(64)}}
            ],
            "requestedLimits": {"wallTimeMs": "1000", "memory": {"limit": "1024"}}
        })
    }

    fn refusal(value: &serde_json::Value) -> String {
        refuse_unknown_execution_keys::<Spec>("spec", value)
            .expect_err("an unknown key is refused")
            .to_string()
    }

    /// Every key the schema defines passes, at the top level, inside struct
    /// fields and inside list elements (bead ley-line-open-7c72ef).
    #[test]
    fn a_receipts_evidence_is_what_the_grant_named() {
        let mut message = capnp::message::Builder::new_default();
        let evidence = crate::EvidenceRef {
            media_type: "application/jwt".to_owned(),
            digest: "blake3-256:00ff".to_owned(),
        };
        set_evidence(message.init_root(), &evidence).unwrap();
        let written = message
            .get_root_as_reader::<execution_capnp::evidence_ref::Reader<'_>>()
            .unwrap();
        assert_eq!(written.get_media_type().unwrap(), "application/jwt");
        let digest = written.get_digest().unwrap();
        assert_eq!(digest.get_algorithm().unwrap(), "blake3-256");
        assert_eq!(digest.get_value().unwrap(), "00ff");
    }

    #[test]
    fn a_spec_of_known_keys_passes() {
        refuse_unknown_execution_keys::<Spec>("spec", &spec()).expect("known keys pass");
    }

    #[test]
    fn an_unknown_top_level_key_is_refused_by_path() {
        let mut value = spec();
        value["workspaceInputz"] = json!([]);
        let error = refusal(&value);
        assert!(
            error.contains("spec.workspaceInputz is not an execution/v1 field"),
            "{error}"
        );
    }

    /// The check descends into a struct field, and through it into a nested
    /// struct field.
    #[test]
    fn an_unknown_key_inside_a_struct_field_is_refused_by_path() {
        let mut value = spec();
        value["executable"]["mediaTyp"] = json!("x");
        let error = refusal(&value);
        assert!(
            error.contains("spec.executable.mediaTyp is not an execution/v1 field"),
            "{error}"
        );

        let mut value = spec();
        value["executable"]["digest"]["valu"] = json!("x");
        let error = refusal(&value);
        assert!(
            error.contains("spec.executable.digest.valu is not an execution/v1 field"),
            "{error}"
        );
    }

    /// The check descends into each element of a list of structs, and into a
    /// struct field of that element.
    #[test]
    fn an_unknown_key_inside_a_list_element_is_refused_by_path() {
        let mut value = spec();
        value["workspaceInputs"][0]["nam"] = json!("repo");
        let error = refusal(&value);
        assert!(
            error.contains("spec.workspaceInputs[0].nam is not an execution/v1 field"),
            "{error}"
        );

        let mut value = spec();
        value["workspaceInputs"][0]["graphRoot"]["algo"] = json!("x");
        let error = refusal(&value);
        assert!(
            error.contains("spec.workspaceInputs[0].graphRoot.algo is not an execution/v1 field"),
            "{error}"
        );
    }

    /// A retired limit key gets its named replacement before the generic
    /// refusal.
    #[test]
    fn a_retired_limit_key_names_its_replacement() {
        let mut value = spec();
        value["requestedLimits"]["memoryBytes"] = json!("1");
        let error = refusal(&value);
        assert!(
            error.contains("spec.requestedLimits.memoryBytes"),
            "{error}"
        );
        assert!(error.contains("memory.limit"), "{error}");
    }

    /// The root type must be a struct; anything else is refused rather than
    /// passed unchecked.
    #[test]
    fn a_non_struct_root_is_refused() {
        let error = refuse_unknown_execution_keys::<capnp::text::Owned>("spec", &json!({}))
            .expect_err("a non-struct root is refused")
            .to_string();
        assert!(error.contains("is not an execution/v1 struct"), "{error}");
    }
}
