//! Only an unscoped administrator on a protected connection can manage a host. Other viewers
//! receive public descriptions and status. Registration alone never means a program is running.

use super::connector_routes::resolve_scope;
use super::*;
use crate::auth::Transport;
use yunta_domain::id::BridgeName;
use yunta_protocol::connectors::*;
use yunta_protocol::methods::EmptyParams;

/// A deserialization error can quote an unexpected credential. Keep it out of diagnostics.
fn private_params<T: DeserializeOwned>(params: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(params).map_err(|_| {
        ProtocolError::invalid(
            "connector_settings",
            "Check the connector fields and try again.",
        )
    })
}

impl Dispatcher {
    fn external_bridges(&self) -> Result<BTreeSet<BridgeName>, ProtocolError> {
        let now = now_epoch_ms();
        let mut external: BTreeSet<_> = self.known_bridges()?.1.into_keys().collect();
        for token in self.tokens.list()? {
            if token.role == Role::BridgeRelay
                && !token.revoked
                && token.expires_at_ms.is_none_or(|t| t > now)
            {
                if let Ok(name) = BridgeName::parse(&token.name) {
                    external.insert(name);
                }
            }
        }
        Ok(external)
    }

    pub(super) async fn connector_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let supported = self.connectors.enabled();
        let can_manage =
            supported && workspaces::manager(auth) && auth.transport == Transport::Protected;
        if method == "connector.list" {
            let _: EmptyParams = parse_params(params)?;
            let external = self.external_bridges()?;
            let items = self.connectors.list(can_manage, &external).await?;
            return to_val(ConnectorListResult {
                items,
                can_manage,
                remote: self.is_remote_mode(),
                supported,
                catalog: if can_manage {
                    self.connector_catalog()?
                } else {
                    ConnectorCatalog::default()
                },
            });
        }
        if !can_manage {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("connector_host"),
                "An administrator manages connectors on the host that runs Yunta.",
            ));
        }
        match method {
            "connector.install" => {
                let change: ConnectorChange = parse_params(params)?;
                let external = self.external_bridges()?.contains(&change.name);
                self.connectors.install(change, external).await?;
            }
            "connector.check" => {
                let found = self.connectors.check(private_params(params)?).await?;
                return to_val(found);
            }
            "connector.save" => {
                let me = self
                    .self_weak
                    .lock()
                    .ok()
                    .and_then(|s| s.as_ref()?.upgrade())
                    .ok_or_else(|| ProtocolError::internal("The connector host is not running."))?;
                self.connectors.save(&me, private_params(params)?).await?;
            }
            "connector.preview" => {
                let scope: ConnectorScope = parse_params(params)?;
                let targets = resolve_scope(&self.connector_catalog()?, &scope)?;
                return to_val(ConnectorPreviewResult { targets });
            }
            "connector.remove" => self.connectors.remove(parse_params(params)?).await?,
            _ => return Err(ProtocolError::not_found("method", method)),
        }
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }
}
