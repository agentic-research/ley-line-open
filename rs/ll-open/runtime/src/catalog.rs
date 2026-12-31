//! Explicit catalog-backed resolution from schema identities to backend requests.
//!
//! The catalog is deliberately boring: it is an embedding-owned table that
//! binds an authenticated executable artifact and workspace graph roots to a
//! content-addressed rootfs and guest-relative entrypoint. It never accepts or
//! derives host paths from a wire request. Backend implementations resolve the
//! returned rootfs digest beneath their own configured CAS root.

use std::collections::HashMap;

use serde::Deserialize;

use crate::{
    ExecutionError, ExecutionRequest, ExecutionResolver,
    authorization::{AuthorizedExecution, WorkspaceInput},
    model::DigestRef,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ArtifactKey {
    digest: String,
    media_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogEntry {
    rootfs: DigestRef,
    executable: String,
    workspace_inputs: Vec<CatalogWorkspace>,
}

/// Builder for a trusted execution catalog.
#[derive(Debug, Default)]
pub struct CatalogBuilder {
    entries: Vec<(ArtifactKey, CatalogEntry)>,
}

impl CatalogBuilder {
    pub fn entry(
        mut self,
        artifact_digest: impl Into<String>,
        media_type: impl Into<String>,
        rootfs: DigestRef,
        executable: impl Into<String>,
        workspace_inputs: Vec<WorkspaceInput>,
    ) -> Self {
        self.entries.push((
            ArtifactKey {
                digest: artifact_digest.into(),
                media_type: media_type.into(),
            },
            CatalogEntry {
                rootfs,
                executable: executable.into(),
                workspace_inputs: workspace_inputs
                    .into_iter()
                    .map(|input| CatalogWorkspace::Pinned {
                        name: input.name,
                        graph_root: input.graph_root,
                    })
                    .collect(),
            },
        ));
        self
    }

    pub fn build(self) -> Result<CatalogResolver, ExecutionError> {
        let mut entries = HashMap::with_capacity(self.entries.len());
        for (key, entry) in self.entries {
            if key.digest.is_empty() || key.media_type.is_empty() {
                return Err(ExecutionError::invalid(
                    "catalog artifact identity must not be empty",
                ));
            }
            entry.rootfs.validate_blake3()?;
            validate_guest_path(&entry.executable)?;
            if entries.insert(key, entry).is_some() {
                return Err(ExecutionError {
                    code: crate::ErrorCode::ResourceConflict,
                    retryable: false,
                    detail: "catalog contains duplicate artifact identity".into(),
                });
            }
        }
        Ok(CatalogResolver { entries })
    }
}

/// Trusted resolver backed by an explicit content-addressed execution catalog.
#[derive(Debug, Clone, Default)]
pub struct CatalogResolver {
    entries: HashMap<ArtifactKey, CatalogEntry>,
}

impl CatalogResolver {
    /// Load the explicit, embedding-owned catalog document used by the
    /// first-party execution daemon. This document is configuration, not a
    /// replacement for the signed execution/v1 wire schema.
    pub fn from_json(bytes: &[u8]) -> Result<Self, ExecutionError> {
        Self::load(bytes, false)
    }

    /// Load a catalog for a daemon that serves its own source-backed workspace.
    /// The daemon must verify the signed workspace grant's tree address when it
    /// opens the share, as it does for catalogs with pinned workspace inputs.
    pub fn from_json_with_served_workspace(bytes: &[u8]) -> Result<Self, ExecutionError> {
        Self::load(bytes, true)
    }

    fn load(bytes: &[u8], serves_workspace: bool) -> Result<Self, ExecutionError> {
        let document: CatalogDocument = serde_json::from_slice(bytes).map_err(|error| {
            ExecutionError::invalid(format!("invalid execution catalog: {error}"))
        })?;
        let mut builder = CatalogBuilder::default();
        for entry in document.entries {
            for input in &entry.workspace_inputs {
                if let CatalogWorkspace::Served { served, .. } = input
                    && !(*served && serves_workspace)
                {
                    return Err(ExecutionError::invalid(
                        "a served catalog workspace requires served: true and a source-backed workspace provider",
                    ));
                }
            }
            builder.entries.push((
                ArtifactKey {
                    digest: entry.artifact_digest,
                    media_type: entry.media_type,
                },
                CatalogEntry {
                    rootfs: entry.rootfs,
                    executable: entry.executable,
                    workspace_inputs: entry.workspace_inputs,
                },
            ));
        }
        builder.build()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogDocument {
    entries: Vec<CatalogEntryDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogEntryDocument {
    #[serde(rename = "artifactDigest")]
    artifact_digest: String,
    #[serde(rename = "mediaType")]
    media_type: String,
    rootfs: DigestRef,
    executable: String,
    #[serde(rename = "workspaceInputs")]
    workspace_inputs: Vec<CatalogWorkspace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum CatalogWorkspace {
    Pinned {
        name: String,
        #[serde(rename = "graphRoot")]
        graph_root: String,
    },
    Served {
        name: String,
        served: bool,
    },
}

impl CatalogWorkspace {
    fn admits(&self, input: &WorkspaceInput) -> bool {
        match self {
            Self::Pinned { name, graph_root } => {
                name == &input.name && graph_root == &input.graph_root
            }
            Self::Served { name, .. } => name == &input.name,
        }
    }
}

impl ExecutionResolver for CatalogResolver {
    fn resolve(
        &self,
        authorized: &AuthorizedExecution,
    ) -> Result<ExecutionRequest, ExecutionError> {
        let key = ArtifactKey {
            digest: authorized.intent.executable.digest.clone(),
            media_type: authorized.intent.executable.media_type.clone(),
        };
        let entry = self.entries.get(&key).ok_or_else(|| {
            ExecutionError::identity_mismatch(
                "execution artifact is not present in the trusted catalog",
            )
        })?;
        let inputs = &authorized.intent.workspace_inputs;
        if entry.workspace_inputs.len() != inputs.len()
            || !entry
                .workspace_inputs
                .iter()
                .zip(inputs)
                .all(|(catalog, requested)| catalog.admits(requested))
        {
            return Err(ExecutionError::identity_mismatch(
                "execution workspace identity is not present in the trusted catalog",
            ));
        }
        let request = ExecutionRequest {
            run_id: authorized.run_id.clone(),
            replay_key: authorized.replay_key.clone(),
            rootfs: entry.rootfs.clone(),
            executable: entry.executable.clone(),
            arguments: authorized.intent.arguments.clone(),
            public_environment: authorized.intent.public_environment.clone(),
            allowed_egress: authorized.allowed_egress.clone(),
            // The grant's resolved ceilings, carried and never chosen. Before
            // this the run was built from `intent.requested_limits`, the
            // caller's request, so a grant that narrowed memory from 1 GiB to
            // 512 MiB was checked as narrowing and then ran at 1 GiB. Whether
            // the selected tier can enforce each one is the backend's check
            // (`EnforcedCeilings::check`), not a unit conversion here.
            limits: authorized.limits,
            // Carried, never chosen: this is the digest the grant committed
            // to, forwarded so the supervisor can check the worker's
            // attestation against it. The resolver must not substitute its
            // own — that would make the check compare a value to itself.
            confinement_digest: authorized.confinement_digest.clone(),
            // Same rule as the digest above: carried, never chosen. Before
            // this, the grant's document was parsed and digest-verified in
            // `authorization.rs` and then dropped here, so no dimension it
            // declared could reach the tier that enforces it.
            confinement_manifest: authorized.confinement_manifest.clone(),
            // Carried, never chosen, as the confinement digest is: the
            // workspace authority the grant resolved.
            workspaces: authorized.workspaces.clone(),
        };
        request.validate()?;
        Ok(request)
    }
}

fn validate_guest_path(value: &str) -> Result<(), ExecutionError> {
    use std::path::{Component, Path};
    let path = Path::new(value);
    if value.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(ExecutionError::invalid(
            "catalog executable must be a guest-relative path without traversal",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::authorization::{ArtifactIdentity, SchemaIntent};
    use crate::{MemoryLimits, ResourceLimits};

    fn catalog_fixture() -> (serde_json::Value, AuthorizedExecution) {
        let artifact = "blake3-256:artifact";
        let json = format!(
            r#"{{"entries":[{{
                "artifactDigest":"{artifact}",
                "mediaType":"application/test-executable",
                "rootfs":{{"algorithm":"blake3-256","value":"{}"}},
                "executable":"bin/agent",
                "workspaceInputs":[]
            }}]}}"#,
            "a".repeat(64)
        );
        let evidence = crate::EvidenceRef {
            media_type: "application/test-evidence".into(),
            digest: "blake3-256:evidence".into(),
        };
        let authorized = AuthorizedExecution {
            run_id: "run-1".into(),
            grant_id: "grant-1".into(),
            replay_key: "replay-1".into(),
            spec_digest: "blake3-256:spec".into(),
            grant_digest: "blake3-256:grant".into(),
            workload_identity_evidence: evidence.clone(),
            actor_provenance_evidence: evidence,
            confinement_digest: "blake3-256:confinement".into(),
            // The issuer committed by digest alone. Distinct from carrying a
            // document that disagrees with it — that is refused at
            // authorization — and this fixture exercises the resolver, not the
            // grant reader.
            confinement_manifest: None,
            connections: None,
            backend: crate::BackendClass::Native,
            allowed_egress: Vec::new(),
            intent: SchemaIntent {
                executable: ArtifactIdentity {
                    digest: artifact.into(),
                    media_type: "application/test-executable".into(),
                },
                arguments: Vec::new(),
                public_environment: BTreeMap::new(),
                workspace_inputs: Vec::new(),
                requested_limits: ResourceLimits {
                    wall_time_ms: 2_000,
                    memory: MemoryLimits { limit: 1 << 30 },
                    ..ResourceLimits::default()
                },
            },
            // The grant narrowed the request on both dimensions.
            limits: ResourceLimits {
                wall_time_ms: 1_000,
                memory: MemoryLimits { limit: 512 << 20 },
                ..ResourceLimits::default()
            },
            workspaces: Vec::new(),
        };
        (serde_json::from_str(&json).unwrap(), authorized)
    }

    #[test]
    fn served_workspace_selects_only_the_named_workspace_on_a_source_daemon() {
        let (mut json, mut authorized) = catalog_fixture();
        json["entries"][0]["workspaceInputs"] = serde_json::json!([
            {"name": "repo", "served": true}
        ]);
        let bytes = serde_json::to_vec(&json).unwrap();
        assert!(CatalogResolver::from_json(&bytes).is_err());
        let resolver = CatalogResolver::from_json_with_served_workspace(&bytes).unwrap();
        assert!(resolver.resolve(&authorized).is_err());

        authorized.intent.workspace_inputs.push(WorkspaceInput {
            name: "other".into(),
            graph_root: format!("blake3-256:{}", "b".repeat(64)),
        });
        assert!(resolver.resolve(&authorized).is_err());
        authorized.intent.workspace_inputs[0].name = "repo".into();
        assert!(resolver.resolve(&authorized).is_ok());

        json["entries"][0]["workspaceInputs"][0]["graphRoot"] =
            serde_json::json!(authorized.intent.workspace_inputs[0].graph_root);
        assert!(
            CatalogResolver::from_json_with_served_workspace(&serde_json::to_vec(&json).unwrap())
                .is_err()
        );
    }

    #[test]
    fn json_catalog_is_used_to_resolve_a_guest_entrypoint() {
        let (json, authorized) = catalog_fixture();
        let resolver =
            CatalogResolver::from_json(&serde_json::to_vec(&json).unwrap()).expect("catalog JSON");
        let request = resolver.resolve(&authorized).expect("resolve catalog");
        assert_eq!(request.executable, "bin/agent");
        // The run is held to the grant, not to the caller's request: the
        // resolver once built limits from `requested_limits`, so a narrowed
        // grant ran at the requested 1 GiB.
        assert_eq!(request.limits, authorized.limits);
    }
}
