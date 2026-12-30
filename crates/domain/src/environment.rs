//! Ephemeral environment manifest model, registry/digest validation, egress-blocked
//! Compose manifest generation, and service forwarder environment variables.

use std::collections::BTreeMap;
#[cfg(feature = "full")]
use std::str::FromStr;

#[cfg(feature = "full")]
use oci_spec::distribution::Reference;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default maximum total TTL for one ephemeral environment stack in seconds (15 minutes).
pub const DEFAULT_ENV_MAX_TTL_SECS: u64 = 15 * 60;

/// Default service readiness probe timeout in seconds (30 seconds).
pub const DEFAULT_SERVICE_READINESS_TIMEOUT_SECS: u32 = 30;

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
#[cfg(feature = "full")]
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
        let reference = parse_pinned_oci_reference(svc_name, &svc.image)?;
        let registry = normalize_oci_registry(reference.registry());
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
/// using `serde-saphyr` with zero host bind-mounts and run/environment cleanup labels.
pub fn generate_compose_yaml(run_id: &str, spec: &EnvironmentSpec) -> String {
    #[derive(Serialize)]
    struct ComposeNetwork {
        driver: &'static str,
        internal: bool,
    }
    #[derive(Serialize)]
    struct ComposeLimits<'a> {
        cpus: &'a str,
        memory: &'a str,
    }
    #[derive(Serialize)]
    struct ComposeResources<'a> {
        limits: ComposeLimits<'a>,
    }
    #[derive(Serialize)]
    struct ComposeDeploy<'a> {
        resources: ComposeResources<'a>,
    }
    #[derive(Serialize)]
    struct ComposeService<'a> {
        image: &'a str,
        networks: Vec<&'static str>,
        security_opt: Vec<&'static str>,
        labels: BTreeMap<&'static str, &'a str>,
        deploy: ComposeDeploy<'a>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        environment: &'a BTreeMap<String, String>,
    }
    #[derive(Serialize)]
    struct ComposeFile<'a> {
        networks: BTreeMap<&'static str, ComposeNetwork>,
        services: BTreeMap<&'a str, ComposeService<'a>>,
    }

    let mut networks = BTreeMap::new();
    networks.insert(
        "yunta_isolated",
        ComposeNetwork {
            driver: "bridge",
            internal: true,
        },
    );
    let mut services = BTreeMap::new();
    for (svc_name, svc) in &spec.services {
        let mut labels = BTreeMap::new();
        labels.insert("com.yunta.run", run_id);
        labels.insert("com.yunta.env", spec.name.as_str());
        services.insert(
            svc_name.as_str(),
            ComposeService {
                image: svc.image.as_str(),
                networks: vec!["yunta_isolated"],
                security_opt: vec!["no-new-privileges:true"],
                labels,
                deploy: ComposeDeploy {
                    resources: ComposeResources {
                        limits: ComposeLimits {
                            cpus: svc.resources.cpu.as_str(),
                            memory: svc.resources.memory.as_str(),
                        },
                    },
                },
                environment: &svc.env,
            },
        );
    }
    let body = serde_saphyr::to_string(&ComposeFile { networks, services }).unwrap_or_default();
    format!("# Generated by Yunta: egress-blocked ephemeral environment\n{body}")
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
        if ep.port > 0 {
            vars.insert(format!("YUNTA_ENV_{key}_HOST"), ep.host.clone());
            vars.insert(format!("YUNTA_ENV_{key}_PORT"), ep.port.to_string());
        }
        if let Some(ref sock) = ep.unix_socket {
            vars.insert(format!("YUNTA_ENV_{key}_SOCK"), sock.clone());
        }
    }
    vars
}

#[cfg(feature = "full")]
fn parse_pinned_oci_reference(service: &str, image: &str) -> Result<Reference, EnvValidationError> {
    let reference = Reference::from_str(image).map_err(|_| EnvValidationError::UnpinnedImage {
        service: service.to_string(),
        image: image.to_string(),
    })?;
    let Some(digest) = reference.digest() else {
        return Err(EnvValidationError::UnpinnedImage {
            service: service.to_string(),
            image: image.to_string(),
        });
    };
    let Some(digest_hex) = digest.strip_prefix("sha256:") else {
        return Err(EnvValidationError::UnpinnedImage {
            service: service.to_string(),
            image: image.to_string(),
        });
    };
    let mut decoded = [0u8; 32];
    if digest_hex.bytes().any(|b| b.is_ascii_uppercase())
        || const_hex::decode_to_slice(digest_hex, &mut decoded).is_err()
    {
        return Err(EnvValidationError::UnpinnedImage {
            service: service.to_string(),
            image: image.to_string(),
        });
    }
    Ok(reference)
}

#[cfg(feature = "full")]
fn normalize_oci_registry(registry: &str) -> String {
    let lower = registry.trim().to_ascii_lowercase();
    match lower.as_str() {
        ""
        | "docker.io"
        | "index.docker.io"
        | "registry-1.docker.io"
        | "registry.hub.docker.com" => "docker.io".to_string(),
        _ => lower,
    }
}

#[cfg(feature = "full")]
fn registry_matches(allowed: &str, registry: &str) -> bool {
    let norm = allowed.trim();
    norm == "*" || normalize_oci_registry(norm) == registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "full")]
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

    #[cfg(feature = "full")]
    #[test]
    fn rejects_unpinned_tag_and_unapproved_registry_before_pull() {
        let unpinned = sample_spec("registry.example/org/postgres:16");
        assert!(matches!(
            validate_environment_spec(&unpinned, &["registry.example".into()]),
            Err(EnvValidationError::UnpinnedImage { .. })
        ));

        let digest = "a".repeat(64);
        let unapproved = sample_spec(&format!("evil.registry.io/org/postgres@sha256:{digest}"));
        assert!(matches!(
            validate_environment_spec(&unapproved, &["registry.example".into()]),
            Err(EnvValidationError::UnapprovedRegistry { .. })
        ));

        let valid = sample_spec(&format!("registry.example/org/postgres@sha256:{digest}"));
        assert!(validate_environment_spec(&valid, &["registry.example".into()]).is_ok());

        // Docker Hub alias normalization (`index.docker.io` / `registry-1.docker.io` <-> `docker.io`).
        let hub_alias = sample_spec(&format!("index.docker.io/library/postgres@sha256:{digest}"));
        assert!(validate_environment_spec(&hub_alias, &["docker.io".into()]).is_ok());
        let short_hub = sample_spec(&format!("postgres@sha256:{digest}"));
        assert!(validate_environment_spec(&short_hub, &["registry-1.docker.io".into()]).is_ok());

        let yaml = generate_compose_yaml("run_01", &valid);
        assert!(yaml.contains("internal: true"));
        assert!(yaml.contains("no-new-privileges:true"));
        assert!(!yaml.contains("volumes:"));
        let parsed: serde_json::Value = serde_saphyr::from_str(&yaml).expect("valid compose yaml");
        assert_eq!(
            parsed["services"]["postgres"]["labels"]["com.yunta.run"],
            "run_01"
        );
        assert_eq!(parsed["networks"]["yunta_isolated"]["internal"], true);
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
