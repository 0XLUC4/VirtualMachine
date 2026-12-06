//! What VirtualMachine remembers between runs, next to the machines.

use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub dark: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { dark: true }
    }
}

impl Settings {
    fn path() -> std::path::PathBuf {
        crate::vm::root().join("settings.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        let written = std::fs::create_dir_all(crate::vm::root())
            .and_then(|()| std::fs::write(&path, serde_json::to_string_pretty(self)?));
        if let Err(err) = written {
            eprintln!("VirtualMachine: cannot save {}: {err}", path.display());
        }
    }
}
