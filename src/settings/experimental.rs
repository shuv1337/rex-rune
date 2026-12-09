//! Local previews that are off until someone turns them on in Settings → Experimental.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExperimentalConfig {
    /// Side-by-side slots for sessions from different Rex servers, and tabs pinned across
    /// hosts. Saved pins stay on disk while this is off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub multi_server_workspaces: bool,
}

impl ExperimentalConfig {
    pub fn is_default(&self) -> bool {
        !self.multi_server_workspaces
    }
}
