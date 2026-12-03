//! What a session holds that no reader may be shown, gathered into the one
//! redactor that takes it out of what the session says.

use super::SessionOpenRequest;
use crate::Redactor;

impl SessionOpenRequest {
    /// Takes out of a session's words every secret the session holds: each
    /// declared secret its environment binds and the token of its run tools.
    pub fn redactor(&self) -> Redactor {
        let tokens = self
            .run_tools_endpoint
            .iter()
            .map(|endpoint| endpoint.token.clone());
        Redactor::of_values(self.env.secret.values().cloned().chain(tokens))
    }
}
