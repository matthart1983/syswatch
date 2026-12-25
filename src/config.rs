//! Persistent user config (`~/.config/syswatch/config.toml`).
//!
//! Mirrors netwatch's pattern: a single struct with `Default`, plus
//! `path` / `load` / `save` accessors. `load()` is fail-soft — any
//! filesystem or parse error returns defaults so a missing or
//! hand-corrupted config file never blocks startup.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Allowed range for `tick_ms`, enforced on load, in the settings editor,
/// and by the collector worker.
pub const MIN_TICK_MS: u64 = 100;
pub const MAX_TICK_MS: u64 = 5000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyswatchConfig {
    /// Active theme name (must match a built-in from `crate::ui::theme::THEME_NAMES`).
    pub theme: String,
    /// Active graph style — `"dots"`, one dot per sample, or `"bars"`, one
    /// character per sample.
    pub graph_style: String,
    /// btop-style fade + faint grid effect. When `true`, every chart in the
    /// app renders columns with a right-bright / left-dim color gradient
    /// (newest at full intensity, oldest at ~30%), with a faint dot grid
    /// behind charts at least 16×4 cells. Top-N tables (procs, services,
    /// memory, net) fade row-by-row top-bright / bottom-dim. Off by
    /// default; original solid look is unchanged.
    #[serde(default)]
    pub graph_fade: bool,
    /// View the app opens in — `"full"`, `"lite"` or `"dense"`, matching
    /// `crate::app::VIEW_MODE_NAMES`. Written whenever `V` cycles, so the
    /// choice survives a restart the way the theme does. Unknown values fall
    /// back to `"full"` rather than failing the load.
    #[serde(default = "default_view")]
    pub view: String,
    /// Tab the app opens on. Lowercase tab name, e.g. `"overview"` / `"cpu"`.
    pub default_tab: String,
    /// Take clicks and the wheel. While on, most terminals need Shift held to
    /// select text.
    #[serde(default = "default_mouse")]
    pub mouse: bool,
    /// Sample interval in milliseconds. Clamped to `[100, 5000]` on load.
    pub tick_ms: u64,
}

fn default_mouse() -> bool {
    true
}

fn default_view() -> String {
    "full".into()
}

impl Default for SyswatchConfig {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            graph_style: "dots".into(),
            graph_fade: false,
            view: default_view(),
            default_tab: "overview".into(),
            mouse: true,
            tick_ms: 1000,
        }
    }
}

impl SyswatchConfig {
    /// `~/.config/syswatch/config.toml` on every platform `dirs` knows.
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("syswatch").join("config.toml"))
    }

    /// Read from disk, returning defaults on any error or missing file.
    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        Self::load_from(&path)
    }

    /// [`load`](Self::load) from `path`. Only a regular file of at most
    /// [`MAX_CONFIG_BYTES`](crate::owner_only::MAX_CONFIG_BYTES) is read,
    /// so a FIFO or a device there cannot hold up startup. A file that is
    /// there but cannot be used is named on stderr, and is left as it is.
    fn load_from(path: &Path) -> Self {
        let contents = match crate::owner_only::open_regular(path).and_then(|file| {
            crate::owner_only::read_limited(file, crate::owner_only::MAX_CONFIG_BYTES)
        }) {
            Ok(contents) => contents,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "syswatch: could not read config {}: {e}; using defaults",
                        crate::display_path::display_path(path)
                    );
                }
                return Self::default();
            }
        };
        let mut cfg: Self = toml::from_str(&contents).unwrap_or_default();
        cfg.validate();
        cfg
    }

    /// Clamp / repair fields that may arrive out of range from a hand-edited
    /// config. Called automatically by `load()`; also exercised by tests.
    pub fn validate(&mut self) {
        self.tick_ms = self.tick_ms.clamp(MIN_TICK_MS, MAX_TICK_MS);
        if self.theme.is_empty() {
            self.theme = "dark".into();
        }
        if self.graph_style.is_empty() {
            self.graph_style = "dots".into();
        }
        if self.default_tab.is_empty() {
            self.default_tab = "overview".into();
        }
        // A hand-edited `view = "dense-ish"` must not silently start the app in
        // a view that doesn't exist; fall back rather than fail the load.
        if !crate::app::VIEW_MODE_NAMES.contains(&self.view.as_str()) {
            self.view = default_view();
        }
    }

    /// Write to disk, creating parent dirs as needed.
    pub fn save(&self) -> anyhow::Result<()> {
        let path =
            Self::path().ok_or_else(|| anyhow::anyhow!("cannot determine config directory"))?;
        self.save_to(&path)
    }

    /// [`save`](Self::save) to `path`: the file is 0600, and a directory
    /// this creates is 0700, like everything else syswatch writes. The
    /// new config replaces the old one in a single rename, so a failed
    /// write leaves the old one as it was.
    fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            crate::owner_only::create_dir_all(parent)?;
        }
        let contents = toml::to_string_pretty(self)?;
        crate::atomic_file::replace(path, contents.as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn defaults_are_stable() {
        let c = SyswatchConfig::default();
        assert_eq!(c.theme, "dark");
        assert_eq!(c.graph_style, "dots");
        assert_eq!(c.default_tab, "overview");
        assert_eq!(c.tick_ms, 1000);
    }

    #[test]
    fn validate_clamps_tick_ms() {
        let mut c = SyswatchConfig {
            tick_ms: 50,
            ..Default::default()
        };
        c.validate();
        assert_eq!(c.tick_ms, 100);

        c.tick_ms = 10_000;
        c.validate();
        assert_eq!(c.tick_ms, 5000);
    }

    #[test]
    fn validate_fills_empty_strings() {
        let mut c = SyswatchConfig {
            theme: "".into(),
            graph_style: "".into(),
            graph_fade: false,
            view: "full".into(),
            default_tab: "".into(),
            mouse: true,
            tick_ms: 1000,
        };
        c.validate();
        assert_eq!(c.theme, "dark");
        assert_eq!(c.graph_style, "dots");
        assert_eq!(c.default_tab, "overview");
    }

    #[test]
    fn validate_preserves_valid_values() {
        let mut c = SyswatchConfig {
            theme: "dracula".into(),
            graph_style: "dots".into(),
            graph_fade: true,
            view: "full".into(),
            default_tab: "cpu".into(),
            mouse: true,
            tick_ms: 500,
        };
        let before = c.clone();
        c.validate();
        // Validate is idempotent for in-range values.
        assert_eq!(c.theme, before.theme);
        assert_eq!(c.graph_style, before.graph_style);
        assert_eq!(c.default_tab, before.default_tab);
        assert_eq!(c.tick_ms, before.tick_ms);
    }

    #[test]
    fn round_trip_through_toml() {
        let original = SyswatchConfig {
            theme: "nord".into(),
            graph_style: "dots".into(),
            graph_fade: true,
            view: "full".into(),
            default_tab: "memory".into(),
            mouse: true,
            tick_ms: 750,
        };
        let s = toml::to_string_pretty(&original).unwrap();
        let parsed: SyswatchConfig = toml::from_str(&s).unwrap();
        assert_eq!(parsed.theme, original.theme);
        assert_eq!(parsed.graph_style, original.graph_style);
        assert_eq!(parsed.default_tab, original.default_tab);
        assert_eq!(parsed.tick_ms, original.tick_ms);
    }

    #[cfg(unix)]
    #[test]
    fn saved_config_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("syswatch").join("config.toml");
        let cfg = SyswatchConfig {
            theme: "nord".into(),
            ..Default::default()
        };
        cfg.save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let parsed: SyswatchConfig = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.theme, "nord");

        // A config an older syswatch wrote at 0644 is narrowed by the next save.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        cfg.save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn missing_fields_use_defaults_via_serde() {
        // `#[serde(default)]` on the struct means an empty file deserializes
        // to the same shape as Default::default().
        let parsed: SyswatchConfig = toml::from_str("").unwrap();
        let default = SyswatchConfig::default();
        assert_eq!(parsed.theme, default.theme);
        assert_eq!(parsed.graph_style, default.graph_style);
        assert_eq!(parsed.tick_ms, default.tick_ms);
    }

    #[test]
    fn load_reads_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "theme = \"nord\"\ntick_ms = 250\n").unwrap();
        let cfg = SyswatchConfig::load_from(&path);
        assert_eq!(cfg.theme, "nord");
        assert_eq!(cfg.tick_ms, 250);
    }

    #[test]
    fn load_of_a_missing_file_is_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = SyswatchConfig::load_from(&dir.path().join("config.toml"));
        assert_eq!(cfg.tick_ms, SyswatchConfig::default().tick_ms);
    }

    #[test]
    fn load_of_an_oversized_file_is_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut text = String::from("tick_ms = 250\n");
        let filler = "# filler line to pad the file out\n";
        while text.len() as u64 <= crate::owner_only::MAX_CONFIG_BYTES {
            text.push_str(filler);
        }
        fs::write(&path, &text).unwrap();
        let cfg = SyswatchConfig::load_from(&path);
        assert_eq!(cfg.tick_ms, SyswatchConfig::default().tick_ms);
    }

    #[cfg(unix)]
    #[test]
    fn load_of_a_fifo_returns_the_defaults_at_once_and_save_leaves_it() {
        use std::os::unix::fs::FileTypeExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::owner_only::tests::make_fifo(&path);

        let load_path = path.clone();
        let cfg =
            crate::owner_only::tests::within_seconds(move || SyswatchConfig::load_from(&load_path));
        assert_eq!(cfg.tick_ms, SyswatchConfig::default().tick_ms);

        assert!(cfg.save_to(&path).is_err());
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
    }
}
