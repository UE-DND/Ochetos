use crate::theme::{AppearanceMode, type_scale};
use directories::ProjectDirs;
use ochetos_core::error::{OchetosError, Result};
use ochetos_core::l10n::AppLanguage;
use ochetos_core::project::ProjectConfiguration;
use ochetos_core::serial_traffic::{SerialFormat, SerialLineEnding, SerialSnippet};
use ochetos_workbench::layout::WorkbenchLayout;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use uuid::Uuid;

pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// Restorable navigation destination. Only real projects carry a directory ID.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "id")]
pub enum Page {
    Project(Uuid),
    Devices,
    Flash,
    Serial,
    Toolchains,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredProjectEntry {
    pub id: Uuid,
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectPreferences {
    pub configuration: ProjectConfiguration,
    pub selected_monitor_port: Option<String>,
    pub auto_reconnect: bool,
    pub show_timestamps: bool,
    pub receive_format: SerialFormat,
    pub send_format: SerialFormat,
    pub line_ending: Option<SerialLineEnding>,
    pub selected_flash_port: Option<String>,
    pub selected_probe_id: Option<u64>,
    pub selected_dfu_id: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProjectSort {
    #[default]
    Added,
    Name,
    Recent,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "persisted independent user preference flags"
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SettingsData {
    pub version: u32,
    pub language: AppLanguage,
    pub appearance: AppearanceMode,
    pub text_scale: f32,
    pub flash_preferences: ProjectPreferences,
    pub serial_preferences: ProjectPreferences,
    pub last_page: Option<Page>,
    pub workbench_layout: WorkbenchLayout,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    pub inspector_visible: bool,
    pub inspector_width: f32,
    pub console_font_size: f32,
    pub terminal_font_size: f32,
    pub terminal_minimum_contrast: f32,
    pub terminal_managed_path: bool,
    pub serial_snippets: Vec<SerialSnippet>,
    pub auto_check_updates: bool,
    pub skipped_update_version: Option<String>,
    pub projects: Vec<StoredProjectEntry>,
    pub project_sort: ProjectSort,
    pub recent_projects: Vec<Uuid>,
    /// Stored as opaque JSON values so a corrupt per-project block never breaks other projects.
    pub project_preferences: HashMap<String, serde_json::Value>,
}

impl Default for SettingsData {
    fn default() -> Self {
        Self {
            version: SETTINGS_SCHEMA_VERSION,
            language: AppLanguage::System,
            appearance: AppearanceMode::System,
            text_scale: 1.0,
            flash_preferences: ProjectPreferences::default(),
            serial_preferences: ProjectPreferences::default(),
            last_page: None,
            workbench_layout: WorkbenchLayout::default(),
            sidebar_visible: true,
            sidebar_width: 260.0,
            inspector_visible: false,
            inspector_width: 296.0,
            console_font_size: type_scale::MONO_PX,
            terminal_font_size: type_scale::MONO_PX,
            terminal_minimum_contrast: 45.0,
            terminal_managed_path: false,
            serial_snippets: Vec::new(),
            auto_check_updates: true,
            skipped_update_version: None,
            projects: Vec::new(),
            project_sort: ProjectSort::Added,
            recent_projects: Vec::new(),
            project_preferences: HashMap::new(),
        }
    }
}

impl SettingsData {
    fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        if self.version != SETTINGS_SCHEMA_VERSION
            || !self.workbench_layout.is_valid()
            || !(0.85..=1.35).contains(&self.text_scale)
            || !(8.0..=40.0).contains(&self.console_font_size)
            || !(8.0..=40.0).contains(&self.terminal_font_size)
            || !(0.0..=106.0).contains(&self.terminal_minimum_contrast)
            || !(204.0..=340.0).contains(&self.sidebar_width)
            || !(240.0..=400.0).contains(&self.inspector_width)
            || self
                .projects
                .iter()
                .any(|p| p.id.is_nil() || !ids.insert(p.id) || !p.path.is_absolute())
        {
            return Err(OchetosError::tr("error.invalidLayout"));
        }
        self.flash_preferences.configuration.validate()?;
        self.serial_preferences.configuration.validate()?;
        Ok(())
    }
}

pub struct PreferencesStore {
    file: PathBuf,
    data: SettingsData,
}

impl PreferencesStore {
    pub fn default_file() -> Result<PathBuf> {
        ProjectDirs::from("com", "ochetos", "Ochetos")
            .map(|d| d.config_dir().join("settings.json"))
            .ok_or_else(|| OchetosError::tr("error.home"))
    }

    pub fn load_or_default(file: PathBuf) -> Result<Self> {
        let data = match std::fs::read(&file) {
            Ok(bytes) => {
                let parsed: SettingsData =
                    serde_json::from_slice(&bytes).map_err(|e| OchetosError::Io(e.to_string()))?;
                parsed.validate()?;
                parsed
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SettingsData::default(),
            Err(e) => return Err(OchetosError::Io(e.to_string())),
        };
        Ok(Self { file, data })
    }

    pub const fn data(&self) -> &SettingsData {
        &self.data
    }

    pub const fn data_mut(&mut self) -> &mut SettingsData {
        &mut self.data
    }

    /// Lazy per-project decode; a corrupt block is reported without mutating other projects.
    pub fn project_prefs(&self, id: Uuid) -> std::result::Result<ProjectPreferences, String> {
        let key = id.to_string();
        let Some(val) = self.data.project_preferences.get(&key) else {
            return Ok(ProjectPreferences::default());
        };
        let prefs: ProjectPreferences =
            serde_json::from_value(val.clone()).map_err(|e| e.to_string())?;
        prefs.configuration.validate().map_err(|e| e.to_string())?;
        Ok(prefs)
    }

    pub fn set_project_prefs(&mut self, id: Uuid, prefs: &ProjectPreferences) -> Result<()> {
        prefs.configuration.validate()?;
        let val = serde_json::to_value(prefs).map_err(|e| OchetosError::Io(e.to_string()))?;
        self.data.project_preferences.insert(id.to_string(), val);
        Ok(())
    }

    /// Persist the new location before closing any sessions at the old location.
    pub fn relocate_project(&mut self, id: Uuid, new_path: PathBuf) -> Result<()> {
        self.edit_projects(|data| {
            let Some(entry) = data.projects.iter_mut().find(|p| p.id == id) else {
                return;
            };
            if let Some(name) = new_path.file_name() {
                entry.name = name.to_string_lossy().into_owned();
            }
            entry.path = new_path;
        })
    }

    /// Forget the project, its configuration and navigation references together.
    pub fn remove_project(&mut self, id: Uuid) -> Result<()> {
        self.edit_projects(|data| {
            data.projects.retain(|p| p.id != id);
            data.recent_projects.retain(|entry| *entry != id);
            data.project_preferences.remove(&id.to_string());
            if data.last_page == Some(Page::Project(id)) {
                data.last_page = None;
            }
        })
    }

    fn edit_projects(&mut self, edit: impl FnOnce(&mut SettingsData)) -> Result<()> {
        let previous = self.data.clone();
        edit(&mut self.data);
        if let Err(err) = self.save() {
            self.data = previous;
            return Err(err);
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        self.data.validate()?;
        let json =
            serde_json::to_vec_pretty(&self.data).map_err(|e| OchetosError::Io(e.to_string()))?;
        ochetos_core::atomic_write_bytes(&self.file, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ochetos_core::project::FlashMethod;

    #[test]
    fn invalid_settings_are_rejected_and_left_intact() {
        let file = std::env::temp_dir().join(format!("settings-{}.json", Uuid::new_v4()));
        for json in [
            r#"{"version":2}"#,
            r#"{"textScale":0}"#,
            r#"{"inspectorWidth":10}"#,
            r#"{"terminalMinimumContrast":107}"#,
            "{",
        ] {
            std::fs::write(&file, json).unwrap();
            assert!(PreferencesStore::load_or_default(file.clone()).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), json);
        }
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn invalid_window_geometry_cannot_replace_readable_settings() {
        let file = std::env::temp_dir().join(format!("settings-{}.json", Uuid::new_v4()));
        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        store.data_mut().sidebar_width = 270.0;
        store.save().unwrap();
        let original = store.data().clone();
        for invalid in [f32::NAN, 0.0, f32::INFINITY] {
            store.data_mut().sidebar_width = invalid;
            assert!(store.save().is_err());
        }
        let restored = PreferencesStore::load_or_default(file.clone()).unwrap();
        assert_eq!(restored.data(), &original);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn standalone_preferences_round_trip_without_creating_a_project() {
        let file = std::env::temp_dir().join(format!("standalone-{}.json", Uuid::new_v4()));
        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        let data = store.data_mut();
        data.last_page = Some(Page::Flash);
        data.serial_preferences.selected_monitor_port = Some("COM3".into());
        data.flash_preferences.configuration.flash = FlashMethod::Uart;
        data.flash_preferences.selected_flash_port = Some("COM7".into());
        store.save().unwrap();
        store
            .data_mut()
            .serial_preferences
            .configuration
            .serial
            .baud = 0;
        assert!(store.save().is_err());
        let saved = PreferencesStore::load_or_default(file.clone()).unwrap();
        assert_eq!(saved.data().last_page, Some(Page::Flash));
        assert_eq!(
            saved
                .data()
                .serial_preferences
                .selected_monitor_port
                .as_deref(),
            Some("COM3")
        );
        assert_eq!(
            saved
                .data()
                .flash_preferences
                .selected_flash_port
                .as_deref(),
            Some("COM7")
        );
        assert_eq!(saved.data().serial_preferences.selected_flash_port, None);
        assert_eq!(saved.data().flash_preferences.selected_monitor_port, None);
        assert_eq!(saved.data().projects.len(), 0);
        assert_eq!(saved.data().project_preferences.len(), 0);
        std::fs::remove_file(file).unwrap();
    }
    #[test]
    fn older_settings_use_default_terminal_contrast_without_schema_migration() {
        let file = std::env::temp_dir().join(format!("settings-{}.json", Uuid::new_v4()));
        std::fs::write(&file, r#"{"version":1}"#).unwrap();

        let store = PreferencesStore::load_or_default(file.clone()).unwrap();

        assert_eq!(store.data().terminal_minimum_contrast, 45.0);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn atomic_roundtrip_relocate_and_corrupt_per_project_isolation() {
        let dir = std::env::temp_dir().join(format!("ochetos-prefs-{}", Uuid::new_v4()));
        let file = dir.join("settings.json");
        let id_good = Uuid::new_v4();
        let id_bad = Uuid::new_v4();

        let mut store = PreferencesStore::load_or_default(file.clone()).unwrap();
        store.data_mut().terminal_minimum_contrast = 75.0;
        store.data_mut().projects = vec![
            StoredProjectEntry {
                id: id_good,
                name: "good".into(),
                path: dir.join("old-path"),
            },
            StoredProjectEntry {
                id: id_bad,
                name: "bad".into(),
                path: dir.join("bad-path"),
            },
        ];
        let good_prefs = ProjectPreferences {
            configuration: ProjectConfiguration {
                flash: FlashMethod::Dfu,
                ..Default::default()
            },
            ..Default::default()
        };
        store.set_project_prefs(id_good, &good_prefs).unwrap();
        store.data_mut().project_preferences.insert(
            id_bad.to_string(),
            serde_json::json!({"configuration": 12345}),
        );
        store
            .relocate_project(id_good, dir.join("new-path"))
            .unwrap();

        let reloaded = PreferencesStore::load_or_default(file).unwrap();
        assert_eq!(reloaded.data().terminal_minimum_contrast, 75.0);
        assert_eq!(reloaded.data().projects[0].path, dir.join("new-path"));
        assert_eq!(
            reloaded.project_prefs(id_good).unwrap().configuration.flash,
            FlashMethod::Dfu
        );
        assert!(reloaded.project_prefs(id_bad).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
