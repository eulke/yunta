//! Ephemeral environment manifest model, registry/digest validation, egress-blocked
//! Compose manifest generation, and service forwarder environment variables.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default maximum total TTL for one ephemeral environment stack in seconds (15 minutes).
pub const DEFAULT_ENV_MAX_TTL_SECS: u64 = 15 * 60;

/// Default service readiness probe timeout in seconds (30 seconds).
pub const DEFAULT_SERVICE_READINESS_TIMEOUT_SECS: u32 = 30;

/// Exact hex length of an OCI SHA-256 image digest (`64` hex characters).
const SHA256_HEX_LEN: usize = 64;

/// Maximum teardown duration budget in milliseconds (10 seconds).
pub const ENV_TEARDOWN_BUDGET_MS: u64 = 10_000;

/// Reset strategy applied between runs or stability passes inside an ephemeral environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnvResetStrategy {
    #[default]
    Recreate,
    TemplateClone,
    Truncate,
}

/// Readiness probe declaration for one environment service container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvServiceReadiness {
    pub tcp_port: u16,
    #[serde(default = "default_readiness_timeout")]
    pub timeout_secs: u32,
}

const fn default_readiness_timeout() -> u32 {
    DEFAULT_SERVICE_READINESS_TIMEOUT_SECS
}

/// CPU and memory limits applied to one environment service container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvServiceResources {
    pub cpu: String,
    pub memory: String,
}

impl Default for EnvServiceResources {
    fn default() -> Self {
        Self {
            cpu: "1".to_string(),
            memory: "1Gi".to_string(),
        }
    }
}

/// One allowlisted service declared under `workspace.environments.<name>.services`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvServiceSpec {
    pub image: String,
    pub port: u16,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub readiness: Option<EnvServiceReadiness>,
    #[serde(default)]
    pub resources: EnvServiceResources,
}

/// Strict allowlisted manifest for one ephemeral test environment stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvironmentSpec {
    pub name: String,
    #[serde(default = "default_env_max_ttl")]
    pub max_total_ttl_secs: u64,
    #[serde(default)]
    pub reset_strategy: EnvResetStrategy,
    #[serde(default)]
    pub seed_command: Option<String>,
    pub services: BTreeMap<String, EnvServiceSpec>,
}

const fn default_env_max_ttl() -> u64 {
    DEFAULT_ENV_MAX_TTL_SECS
}

/// Runtime service forwarder endpoint exposed to confined runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvEndpointBinding {
    pub service: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub unix_socket: Option<String>,
}

/// Validation failure for an ephemeral environment specification.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EnvValidationError {
    #[error("environment `{0}` declares no services")]
    EmptyServices(String),
    #[error("service `{service}` image `{image}` must be pinned by `@sha256:<64 hex>` digest")]
    UnpinnedImage { service: String, image: String },
    #[error("service `{service}` image registry `{registry}` is not permitted by policy")]
    UnapprovedRegistry { service: String, registry: String },
    #[error("service `{service}` has invalid port `0`")]
    InvalidPort { service: String },
    #[error("environment `{0}` exceeds parallel environment limit `{1}`")]
    ParallelLimitExceeded(String, u32),
}

/// Validates an [`EnvironmentSpec`] strictly before any container pull or provisioning.
///
/// Every image must carry a 64-character `@sha256:` digest pin, and its registry host
/// must match `allowed_registries` (when non-empty).
pub fn validate_environment_spec(
    spec: &EnvironmentSpec,
    allowed_registries: &[String],
) -> Result<(), EnvValidationError> {
    if spec.services.is_empty() {
        return Err(EnvValidationError::EmptyServices(spec.name.clone()));
    }
    for (svc_name, svc) in &spec.services {
        if svc.port == 0 {
            return Err(EnvValidationError::InvalidPort {
                service: svc_name.clone(),
            });
        }
        verify_digest_pin(svc_name, &svc.image)?;
        let registry = extract_image_registry(&svc.image);
        if !allowed_registries.is_empty()
            && !allowed_registries
                .iter()
                .any(|allowed| registry_matches(allowed, &registry))
        {
            return Err(EnvValidationError::UnapprovedRegistry {
                service: svc_name.clone(),
                registry,
            });
        }
    }
    Ok(())
}

/// Generates a deterministic, egress-blocked (`internal: true`) Compose manifest YAML
/// with zero host bind-mounts and run/environment cleanup labels.
pub fn generate_compose_yaml(run_id: &str, spec: &EnvironmentSpec) -> String {
    let mut out = String::new();
    out.push_str("# Generated by Yunta: egress-blocked ephemeral environment\n");
    out.push_str("networks:\n");
    out.push_str("  yunta_isolated:\n");
    out.push_str("    driver: bridge\n");
    out.push_str("    internal: true\n");
    out.push_str("services:\n");
    for (svc_name, svc) in &spec.services {
        out.push_str(&format!("  {svc_name}:\n"));
        out.push_str(&format!("    image: \"{}\"\n", svc.image));
        out.push_str("    networks:\n");
        out.push_str("      - yunta_isolated\n");
        out.push_str("    security_opt:\n");
        out.push_str("      - no-new-privileges:true\n");
        out.push_str("    labels:\n");
        out.push_str(&format!("      com.yunta.run: \"{run_id}\"\n"));
        out.push_str(&format!("      com.yunta.env: \"{}\"\n", spec.name));
        out.push_str("    deploy:\n");
        out.push_str("      resources:\n");
        out.push_str("        limits:\n");
        out.push_str(&format!("          cpus: \"{}\"\n", svc.resources.cpu));
        out.push_str(&format!("          memory: \"{}\"\n", svc.resources.memory));
        if !svc.env.is_empty() {
            out.push_str("    environment:\n");
            for (k, v) in &svc.env {
                out.push_str(&format!("      {k}: \"{v}\"\n"));
            }
        }
    }
    out
}

/// Builds the `YUNTA_ENV_<SERVICE>_HOST`, `_PORT`, and optional `_SOCK` map injected
/// into a confined session or judgment process.
pub fn env_vars_for_endpoints(endpoints: &[EnvEndpointBinding]) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for ep in endpoints {
        let key: String = ep
            .service
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        vars.insert(format!("YUNTA_ENV_{key}_HOST"), ep.host.clone());
        vars.insert(format!("YUNTA_ENV_{key}_PORT"), ep.port.to_string());
        if let Some(ref sock) = ep.unix_socket {
            vars.insert(format!("YUNTA_ENV_{key}_SOCK"), sock.clone());
        }
    }
    vars
}

fn verify_digest_pin(service: &str, image: &str) -> Result<(), EnvValidationError> {
    let Some((_, digest_hex)) = image.split_once("@sha256:") else {
        return Err(EnvValidationError::UnpinnedImage {
            service: service.to_string(),
            image: image.to_string(),
        });
    };
    if digest_hex.len() != SHA256_HEX_LEN || !digest_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EnvValidationError::UnpinnedImage {
            service: service.to_string(),
            image: image.to_string(),
        });
    }
    Ok(())
}

fn extract_image_registry(image: &str) -> String {
    let without_digest = image.split_once('@').map_or(image, |(head, _)| head);
    match without_digest.split_once('/') {
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            first.to_ascii_lowercase()
        }
        _ => "docker.io".to_string(),
    }
}

fn registry_matches(allowed: &str, registry: &str) -> bool {
    let norm = allowed.trim().to_ascii_lowercase();
    norm == "*" || norm == registry
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(image: &str) -> EnvironmentSpec {
        let mut services = BTreeMap::new();
        let mut env = BTreeMap::new();
        env.insert("POSTGRES_DB".into(), "app_test".into());
        services.insert(
            "postgres".into(),
            EnvServiceSpec {
                image: image.into(),
                port: 5432,
                env,
                readiness: Some(EnvServiceReadiness {
                    tcp_port: 5432,
                    timeout_secs: 30,
                }),
                resources: EnvServiceResources::default(),
            },
        );
        EnvironmentSpec {
            name: "postgres-16".into(),
            max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
            reset_strategy: EnvResetStrategy::Recreate,
            seed_command: Some("db-seed".into()),
            services,
        }
    }

    #[test]
    fn rejects_unpinned_tag_and_unapproved_registry_before_pull() {
        let unpinned = sample_spec("ghcr.io/org/postgres:16");
        assert!(matches!(
            validate_environment_spec(&unpinned, &["ghcr.io".into()]),
            Err(EnvValidationError::UnpinnedImage { .. })
        ));

        let digest = "a".repeat(64);
        let unapproved = sample_spec(&format!("evil.registry.io/org/postgres@sha256:{digest}"));
        assert!(matches!(
            validate_environment_spec(&unapproved, &["ghcr.io".into()]),
            Err(EnvValidationError::UnapprovedRegistry { .. })
        ));

        let valid = sample_spec(&format!("ghcr.io/org/postgres@sha256:{digest}"));
        assert!(validate_environment_spec(&valid, &["ghcr.io".into()]).is_ok());

        let yaml = generate_compose_yaml("run_01", &valid);
        assert!(yaml.contains("internal: true"));
        assert!(yaml.contains("no-new-privileges:true"));
        assert!(yaml.contains("com.yunta.run: \"run_01\""));
        assert!(!yaml.contains("volumes:"));
    }

    #[test]
    fn builds_service_forwarder_env_variables() {
        let vars = env_vars_for_endpoints(&[EnvEndpointBinding {
            service: "postgres-main".into(),
            host: "127.0.0.1".into(),
            port: 15432,
            unix_socket: Some("/tmp/yunta/env/postgres-main.sock".into()),
        }]);
        assert_eq!(
            vars.get("YUNTA_ENV_POSTGRES_MAIN_HOST").map(String::as_str),
            Some("127.0.0.1")
        );
        assert_eq!(
            vars.get("YUNTA_ENV_POSTGRES_MAIN_PORT").map(String::as_str),
            Some("15432")
        );
        assert_eq!(
            vars.get("YUNTA_ENV_POSTGRES_MAIN_SOCK").map(String::as_str),
            Some("/tmp/yunta/env/postgres-main.sock")
        );
    }
}
