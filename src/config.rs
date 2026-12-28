//! Loading and saving of Duet's configuration and well-known paths.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::model::{AppConfig, CONFIG_VERSION};

/// `~/.config/duet` (or `$XDG_CONFIG_HOME/duet`).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = xdg_dir("XDG_CONFIG_HOME") {
        dir.join("duet")
    } else {
        home_dir().join(".config").join("duet")
    }
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// Per-user runtime directory (fell back to a temp directory when
/// `XDG_RUNTIME_DIR` is not available).
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = xdg_dir("XDG_RUNTIME_DIR") {
        dir.join("duet")
    } else {
        std::env::temp_dir().join(format!("duet-{}", unsafe { libc::getuid() }))
    }
}

/// `~/.cache/duet` (or `$XDG_CACHE_HOME/duet`).
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = xdg_dir("XDG_CACHE_HOME") {
        dir.join("duet")
    } else {
        home_dir().join(".cache").join("duet")
    }
}

/// An XDG base directory variable, ignoring empty or relative values as the
/// XDG Base Directory specification requires.
pub(crate) fn xdg_dir(variable: &str) -> Option<PathBuf> {
    let value = std::env::var_os(variable)?;
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Load a config file, returning defaults when it does not exist yet.
pub fn load_from(path: &Path) -> Result<AppConfig> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let mut config: AppConfig = serde_json::from_str(&text)
                .with_context(|| format!("cannot parse config file {}", path.display()))?;
            if config.version > CONFIG_VERSION {
                anyhow::bail!(
                    "{} was written by a newer version of Duet (config version {}); refusing to touch it",
                    path.display(),
                    config.version
                );
            }
            config.normalize();
            Ok(config)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AppConfig::default()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Load from the default location.
pub fn load() -> Result<AppConfig> {
    load_from(&config_path())
}

/// Atomically write the config file (temp file + rename).
pub fn save_to(path: &Path, config: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(config).context("cannot serialize config")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, format!("{json}\n"))
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

/// Save to the default location.
pub fn save(config: &AppConfig) -> Result<()> {
    save_to(&config_path(), config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Profile;

    fn temp_path(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "duet-config-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        dir.join("config.json")
    }

    #[test]
    fn missing_file_yields_defaults() {
        let path = temp_path("missing");
        let config = load_from(&path).unwrap();
        assert_eq!(config.profiles.len(), 1);
        assert_eq!(config.active_profile().listeners.len(), 2);
    }

    #[test]
    fn round_trip() {
        let path = temp_path("roundtrip");
        let mut config = AppConfig::default();
        {
            let profile = config.active_profile_mut();
            profile.listeners[0].device = Some("bluez_output.AA.1".into());
            profile.listeners[1].volume = 55;
            profile.listeners[1].delay_ms = 140;
            profile.listeners[0].name = "Milad".into();
        }
        save_to(&path, &config).unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded, config);
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn hands_off_settings_round_trip_and_legacy_configs_default_off() {
        let path = temp_path("hands-off");
        let config = AppConfig {
            hands_off: crate::model::HandsOffSettings {
                start_at_login: true,
                close_to_background: true,
                auto_session: true,
                tray_icon: true,
                global_shortcuts: true,
            },
            ..AppConfig::default()
        };
        save_to(&path, &config).unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.hands_off, config.hands_off);

        // Configs written before Hands-off Movie Night existed load with all
        // five switches off.
        fs::write(
            &path,
            r#"{
              "version": 1,
              "active_profile": "legacy",
              "profiles": [
                { "id": "legacy", "name": "Legacy", "listeners": [] }
              ]
            }"#,
        )
        .unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.hands_off, crate::model::HandsOffSettings::default());
        assert!(!loaded.hands_off.start_at_login);
        assert!(!loaded.hands_off.close_to_background);
        assert!(!loaded.hands_off.auto_session);
        assert!(!loaded.hands_off.tray_icon);
        assert!(!loaded.hands_off.global_shortcuts);

        // Configs with the original three-field hands_off block gain the new
        // desktop-integration switches as off.
        fs::write(
            &path,
            r#"{
              "version": 1,
              "active_profile": "legacy3",
              "profiles": [
                { "id": "legacy3", "name": "Legacy 3", "listeners": [] }
              ],
              "hands_off": {
                "start_at_login": true,
                "close_to_background": true,
                "auto_session": false
              }
            }"#,
        )
        .unwrap();
        let loaded = load_from(&path).unwrap();
        assert!(loaded.hands_off.start_at_login);
        assert!(loaded.hands_off.close_to_background);
        assert!(!loaded.hands_off.auto_session);
        assert!(!loaded.hands_off.tray_icon);
        assert!(!loaded.hands_off.global_shortcuts);
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn new_config_version_is_refused() {
        let path = temp_path("future");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"version": 99, "active_profile": "x", "profiles": []}"#,
        )
        .unwrap();
        let err = load_from(&path).unwrap_err();
        assert!(err.to_string().contains("newer version"));
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn broken_json_is_an_error_not_overwritten() {
        let path = temp_path("broken");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
        fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn multiple_profiles_keep_active_valid() {
        let mut config = AppConfig::default();
        config
            .profiles
            .push(Profile::new("late-night", "Late Night"));
        config.active_profile = "late-night".into();
        assert_eq!(config.active_profile().name, "Late Night");
        config.active_profile_mut().master_volume = 40;
        assert_eq!(config.profiles[1].master_volume, 40);
    }
}
