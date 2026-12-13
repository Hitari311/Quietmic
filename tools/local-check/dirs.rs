//! Local shim of dirs: settings/logs go to a temp folder.
pub fn config_dir() -> Option<std::path::PathBuf> { Some(std::env::temp_dir().join("quietmic-local-config")) }
