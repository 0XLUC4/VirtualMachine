//! What VirtualMachine remembers between runs, in the default machine folder.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub dark: bool,
    /// Where new machines go and machines are listed from; none is `vm::default_root`.
    #[serde(default)]
    pub machine_folder: Option<PathBuf>,
    /// Machine folders added from elsewhere (Add existing machine).
    #[serde(default)]
    pub machines: Vec<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark: true,
            machine_folder: None,
            machines: Vec::new(),
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        crate::vm::default_root().join("settings.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        let written = std::fs::create_dir_all(crate::vm::default_root())
            .and_then(|()| std::fs::write(&path, serde_json::to_string_pretty(self)?));
        if let Err(err) = written {
            eprintln!("VirtualMachine: cannot save {}: {err}", path.display());
        }
    }
}
