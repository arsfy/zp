//! Settings: global (`~/.zp/settings.json`) and per project (`<project>/.zp/settings.json`,
//! only read for trusted projects).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::permissions::jev::JevSettings;
use crate::permissions::{PermissionMode, PermissionPolicy, ReviewBackend};

/// Permission settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PermissionSettings {
    /// The default mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// Model for auto-review, as `provider/model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    /// How much the review model reasons (default `off`); clamped to what it supports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_thinking: Option<zp_ai::ThinkingLevel>,
    /// Personal choice of reviewer (defaults to LLM).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_backend: Option<ReviewBackend>,
    /// Personal endpoint and model for Jev.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_jev: Option<JevSettings>,
    /// Command prefixes that run without asking, e.g. `cargo test`, `git status`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_commands: Vec<String>,
    /// Directories outside the project the tools may use without asking.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<String>,
    /// Whether the system's temporary directories count as scratch space the tools may
    /// use like the project (default on; `false` in either settings file turns it off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_directories: Option<bool>,
}

/// Light or dark UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeChoice {
    /// Follow the system appearance.
    #[default]
    System,
    Dark,
    Light,
}

/// The window edge a side panel is docked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PanelSide {
    Left,
    Right,
}

impl PanelSide {
    pub const ALL: [Self; 2] = [Self::Left, Self::Right];

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }
}

/// Where the side panels of a project window are docked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelSettings {
    /// The sessions sidebar (default left).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<PanelSide>,
    /// The changes / Git panel (default right).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<PanelSide>,
}

impl PanelSettings {
    pub fn sessions(&self) -> PanelSide {
        self.sessions.unwrap_or(PanelSide::Left)
    }

    pub fn changes(&self) -> PanelSide {
        self.changes.unwrap_or(PanelSide::Right)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How a kind of transcript block (thinking, tool card) is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlockDisplay {
    /// Collapsed until clicked.
    Collapsed,
    /// Expanded while in progress, collapsed once done.
    WhileRunning,
    /// Expanded, also when done.
    Expanded,
}

impl BlockDisplay {
    pub const ALL: [Self; 3] = [Self::Collapsed, Self::WhileRunning, Self::Expanded];

    /// Whether a block shown this way starts expanded; `running` while it is in progress.
    pub fn expanded(self, running: bool) -> bool {
        match self {
            Self::Collapsed => false,
            Self::WhileRunning => running,
            Self::Expanded => true,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Collapsed => "Collapsed",
            Self::WhileRunning => "Collapse when done",
            Self::Expanded => "Expanded",
        }
    }
}

/// Which transcript blocks start expanded. A block the user toggles keeps that state,
/// and failed tool calls default to expanded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscriptSettings {
    /// The model's reasoning (default expanded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<BlockDisplay>,
    /// File writes and edits, shown as diffs (default expanded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_edits: Option<BlockDisplay>,
    /// Shell command output (default collapsed when done).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<BlockDisplay>,
    /// Other tool calls: reads, searches, MCP tools (default collapsed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_tools: Option<BlockDisplay>,
}

impl TranscriptSettings {
    pub fn thinking(&self) -> BlockDisplay {
        self.thinking.unwrap_or(BlockDisplay::Expanded)
    }

    pub fn file_edits(&self) -> BlockDisplay {
        self.file_edits.unwrap_or(BlockDisplay::Expanded)
    }

    pub fn commands(&self) -> BlockDisplay {
        self.commands.unwrap_or(BlockDisplay::WhileRunning)
    }

    pub fn other_tools(&self) -> BlockDisplay {
        self.other_tools.unwrap_or(BlockDisplay::Collapsed)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// An OpenAI-compatible (or Anthropic-compatible) endpoint added by the user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomProvider {
    /// Provider id (`[a-z0-9_-]`), also the keychain entry of its key.
    pub id: String,
    pub name: String,
    /// API base URL, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Wire protocol: `openai-completions` (default) or `anthropic-messages`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Extra request headers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Override the endpoint's cache-key behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key_mode: Option<zp_ai::PromptCacheKeyMode>,
    /// Whether this endpoint accepts extended retention.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_long_cache_retention: Option<bool>,
    /// Model ids; empty means the models the endpoint lists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// Other agent harnesses that subagents can run on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HarnessSettings {
    /// The agy CLI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy: Option<crate::subagents::agy::AgySettings>,
}

impl HarnessSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// How subagents run agy, when it is on.
    pub fn agy_config(&self) -> Option<crate::subagents::agy::AgyConfig> {
        self.agy.as_ref().and_then(|agy| agy.config())
    }
}

/// The contents of a `settings.json`. Unknown keys are kept when saving.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Model of new conversations, as `provider/model`; `None` uses the last used model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Reasoning level of new conversations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<zp_ai::ThinkingLevel>,
    /// Name conversations with a short model-generated title (default on).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generate_titles: Option<bool>,
    /// Model that writes commit messages from the Git panel, as `provider/model`; `None`
    /// uses the default model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<ThemeChoice>,
    /// Which transcript blocks start expanded.
    #[serde(skip_serializing_if = "TranscriptSettings::is_default")]
    pub transcript: TranscriptSettings,
    /// Which window edge each side panel is docked to.
    #[serde(skip_serializing_if = "PanelSettings::is_default")]
    pub panels: PanelSettings,
    pub permissions: PermissionSettings,
    /// Optional read-only delegation and model assignments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagents: Option<crate::subagents::SubagentSettings>,
    /// Other agent harnesses subagents can run on (personal settings only).
    #[serde(skip_serializing_if = "HarnessSettings::is_default")]
    pub harnesses: HarnessSettings,
    /// System notifications for background conversations (default on).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifications: Option<bool>,
    /// Check for new versions at startup (default on).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_for_updates: Option<bool>,
    /// Selected release channel (defaults to the channel of this build).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<crate::update::UpdateChannel>,
    /// Releases API endpoint (overridden for development and tests).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_feed: Option<String>,
    /// Prompt-cache policy shared by the GUI and CLI (default `short`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<zp_ai::CacheRetention>,
    /// Context compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<crate::compaction::CompactionSettings>,
    /// User-defined providers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<CustomProvider>,
    /// Shortcut overrides: action name (`zp::NewChat`) → keystrokes (`cmd-k`); an empty
    /// string removes the shortcut.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub keybindings: BTreeMap<String, String>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// `<project>/.zp/settings.json`.
pub fn project_settings_file(root: &Path) -> PathBuf {
    root.join(".zp").join("settings.json")
}

impl Settings {
    /// Reads `path`; a missing file gives the defaults.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("{} is not valid settings", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// Reads `path`, logging problems and falling back to the defaults.
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_else(|error| {
            tracing::warn!(error = %format!("{error:#}"), "ignoring settings");
            Self::default()
        })
    }

    /// Writes the settings to `path` atomically (through a symlink to its target).
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        crate::fs::write_atomic(path, text.as_bytes())
    }
}

/// The settings that apply to a project: global ones, overridden by the project's when it
/// is trusted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectSettings {
    pub global: Settings,
    /// `None` when the project has none or is not trusted.
    pub project: Option<Settings>,
    skill_read_directories: Vec<PathBuf>,
}

impl ProjectSettings {
    /// The delegation policy: personal settings, restricted by the project's.
    pub fn subagents(&self) -> crate::subagents::SubagentSettings {
        let mut settings = crate::subagents::SubagentSettings::effective(
            self.global.subagents.as_ref(),
            self.project
                .as_ref()
                .and_then(|project| project.subagents.as_ref()),
        );
        // Only the personal settings choose the harness programs.
        settings.agy = self.global.harnesses.agy_config();
        settings
    }

    /// Loads the global settings from `data_dir` and, if `trusted`, the project's.
    pub fn load(data_dir: Option<&Path>, root: &Path, trusted: bool) -> Self {
        let global = data_dir
            .map(|dir| Settings::load_or_default(&crate::paths::settings_file(dir)))
            .unwrap_or_default();
        let file = project_settings_file(root);
        let project = (trusted && file.is_file()).then(|| Settings::load_or_default(&file));
        let home = dirs::home_dir();
        let skill_read_directories =
            crate::resources::user_skill_directories(data_dir, home.as_deref()).collect();
        Self {
            global,
            project,
            skill_read_directories,
        }
    }

    /// The permission policy for `root`; `mode` (the user's choice for this project in the
    /// UI or on the command line) wins over the settings files.
    pub fn permission_policy(&self, root: &Path, mode: Option<PermissionMode>) -> PermissionPolicy {
        let global = &self.global.permissions;
        let project = self.project.as_ref().map(|s| &s.permissions);
        let mut directories = Vec::new();
        let mut commands = Vec::new();
        for settings in std::iter::once(global).chain(project) {
            for dir in &settings.additional_directories {
                let path = zp_tools::resolve_path(root, dir);
                directories.push(path.canonicalize().unwrap_or(path));
            }
            commands.extend(settings.allow_commands.iter().cloned());
        }
        PermissionPolicy {
            mode: mode
                .or(project.and_then(|p| p.mode))
                .or(global.mode)
                .unwrap_or_default(),
            root: root.to_path_buf(),
            additional_directories: directories,
            skill_read_directories: self.skill_read_directories.clone(),
            allow_commands: commands,
            review_model: project
                .and_then(|p| p.review_model.clone())
                .or_else(|| global.review_model.clone()),
            review_thinking: project
                .and_then(|p| p.review_thinking)
                .or(global.review_thinking)
                .unwrap_or_default(),
            // The review service receives the proposed call, so only user settings select it.
            review_backend: global.review_backend.unwrap_or_default(),
            review_jev: global.review_jev.clone().unwrap_or_default(),
            temp_directories: if std::iter::once(global)
                .chain(project)
                .any(|settings| settings.temp_directories == Some(false))
            {
                Vec::new()
            } else {
                crate::temp::scratch_roots(root)
                    .into_iter()
                    .map(|root| root.path)
                    .collect()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_and_round_trip() {
        let data = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(
            crate::paths::settings_file(data.path()),
            r#"{"theme": "dark", "permissions": {"mode": "autoEdit", "allowCommands": ["cargo test"], "reviewModel": "openai/gpt-5-mini", "reviewThinking": "low"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".zp")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(
            project_settings_file(&root),
            r#"{"permissions": {"mode": "fullAuto", "allowCommands": ["make"], "additionalDirectories": ["vendor"]}}"#,
        )
        .unwrap();

        let untrusted = ProjectSettings::load(Some(data.path()), &root, false);
        assert_eq!(untrusted.project, None);
        let policy = untrusted.permission_policy(&root, None);
        assert_eq!(policy.mode, PermissionMode::AutoEdit);
        assert_eq!(policy.allow_commands, ["cargo test"]);

        let trusted = ProjectSettings::load(Some(data.path()), &root, true);
        let policy = trusted.permission_policy(&root, None);
        assert_eq!(policy.mode, PermissionMode::FullAuto);
        assert_eq!(policy.allow_commands, ["cargo test", "make"]);
        assert_eq!(policy.additional_directories, [root.join("vendor")]);
        assert_eq!(policy.review_model.as_deref(), Some("openai/gpt-5-mini"));
        assert_eq!(policy.review_thinking, zp_ai::ThinkingLevel::Low);
        assert_eq!(
            trusted
                .permission_policy(&root, Some(PermissionMode::Ask))
                .mode,
            PermissionMode::Ask
        );

        // Unknown keys survive a save.
        let file = crate::paths::settings_file(data.path());
        let mut settings = Settings::load(&file).unwrap();
        settings.permissions.mode = Some(PermissionMode::Ask);
        settings.save(&file).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"theme\": \"dark\""));
        assert!(text.contains("\"mode\": \"ask\""));
        // Invalid files fall back to the defaults.
        std::fs::write(&file, "{ nope").unwrap();
        assert!(Settings::load(&file).is_err());
        assert_eq!(Settings::load_or_default(&file), Settings::default());
    }

    #[test]
    fn general_appearance_providers_and_keys() {
        let text = r#"{
            "defaultModel": "deepseek/deepseek-v4-pro",
            "defaultThinking": "high",
            "generateTitles": false,
            "theme": "light",
            "transcript": {"thinking": "collapsed", "commands": "collapsed"},
            "providers": [{"id": "local", "name": "Local", "baseUrl": "http://localhost:1234/v1", "models": ["m1"]}],
            "keybindings": {"zp::NewChat": "cmd-k"}
        }"#;
        let settings: Settings = serde_json::from_str(text).unwrap();
        assert_eq!(settings.default_thinking, Some(zp_ai::ThinkingLevel::High));
        assert_eq!(settings.theme, Some(ThemeChoice::Light));
        assert_eq!(settings.providers[0].models, ["m1"]);
        assert_eq!(settings.keybindings["zp::NewChat"], "cmd-k");
        let transcript = settings.transcript;
        assert_eq!(transcript.thinking(), BlockDisplay::Collapsed);
        assert_eq!(transcript.commands(), BlockDisplay::Collapsed);
        assert_eq!(transcript.file_edits(), BlockDisplay::Expanded);
        assert_eq!(transcript.other_tools(), BlockDisplay::Collapsed);
        assert!(BlockDisplay::WhileRunning.expanded(true));
        assert!(!BlockDisplay::WhileRunning.expanded(false));
        let back: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(back, settings);
        // Defaults stay out of the file.
        assert_eq!(
            TranscriptSettings::default().thinking(),
            BlockDisplay::Expanded
        );
        assert_eq!(
            serde_json::to_string(&Settings::default()).unwrap(),
            r#"{"permissions":{}}"#
        );
    }
}
