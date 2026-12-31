use std::path::PathBuf;

use serde::{Serialize, Deserialize};

/// Global only: neither an endpoint nor the command line can set it.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StatsConf {
    /// Keep the relayed bytes of every listener in this file.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

impl StatsConf {
    pub fn is_empty(&self) -> bool {
        self.file.is_none()
    }

    pub fn build(self) -> Option<PathBuf> {
        let file = self.file?;
        assert!(!file.is_empty(), "stats.file must not be empty");
        Some(file.into())
    }
}
