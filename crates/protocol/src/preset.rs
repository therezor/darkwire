//! A preset: one YAML file that adds a set of agents to an install.
//!
//! Its agents become ordinary entries in `agents.list`. Nothing records where
//! they came from, so editing or deleting one works as it does for any other.
//!
//! A preset is written by a stranger, so the shape leaves out everything that
//! belongs to the install: the model, the provider, the network, the exec rules
//! and how a container is hardened. Unknown keys are refused rather than
//! dropped, so a file that asks for one of those says so instead of installing
//! without it.

use garde::Validate;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{AgentEntry, ReasoningEffort, SubagentRef};
use crate::environment::EnvironmentDefinition;
use crate::json::{MAX_SAFE_INTEGER, literal, positive, prefault};
use crate::tools::ToolPermissions;

literal! {
    /// The one format this build reads.
    pub struct PresetSchemaVersion = "darkwire.preset/1";
}

/// One agent, in the words `agents.list` uses for the same settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PresetAgent {
    /// Shown in the UI. Empty falls back to the id.
    #[serde(default)]
    pub label: String,
    /// Replaces the built-in system prompt. May use its placeholders.
    #[garde(length(utf16, min = 1))]
    pub system_prompt: String,
    /// Absent means the agent does not have the tool.
    #[serde(default)]
    pub tools: ToolPermissions,
    /// Other agents in this preset that this one may ask.
    #[serde(default)]
    #[garde(dive)]
    pub subagents: Vec<SubagentRef>,
    /// Unset sends none, and the provider applies its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(range(min = 0.0, max = 2.0))]
    pub temperature: Option<f64>,
    /// How hard to think. Unset sends nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Tool round-trips per turn. Unset takes the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(inner(range(min = 1, max = MAX_SAFE_INTEGER)))]
    #[schemars(range(min = 1, max = MAX_SAFE_INTEGER), transform = positive)]
    pub max_tool_iterations: Option<u64>,
}

/// What the container may spend. Unset takes the usual default.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PresetLimits {
    /// Memory, in megabytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(inner(range(min = 1, max = MAX_SAFE_INTEGER)))]
    #[schemars(range(min = 1, max = MAX_SAFE_INTEGER), transform = positive)]
    pub memory_mb: Option<u64>,
    /// CPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(range(min = 0.1))]
    pub cpus: Option<f64>,
}

/// The container the preset's agents run commands in.
///
/// Installing writes an ordinary environment definition named after the preset,
/// with the default hardening and no network.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PresetEnvironment {
    /// `name@sha256:<digest>`, in a registry the reader can pull from.
    #[garde(length(utf16, min = 1))]
    pub image: String,
    /// What the image holds. The agents are told this.
    #[garde(length(utf16, min = 1))]
    pub prompt: String,
    /// What it may spend.
    #[serde(default)]
    #[schemars(transform = prefault)]
    #[garde(dive)]
    pub limits: PresetLimits,
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct Preset {
    /// Which format this file is written in.
    pub schema: PresetSchemaVersion,
    /// Names the preset. Not a prefix: agents install under their own ids.
    #[garde(length(utf16, min = 1, max = 40))]
    pub id: String,
    /// The author's own version string.
    #[serde(default = "default_version")]
    pub version: String,
    /// Shown in the UI. Empty falls back to the id.
    #[serde(default)]
    pub label: String,
    /// What it is for, in a sentence. Shown before installing.
    #[serde(default)]
    pub description: String,
    /// Unset, the agents run where the default agent does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(dive)]
    pub environment: Option<PresetEnvironment>,
    /// Agent id to agent.
    #[garde(custom(crate::json::validate_map_values))]
    pub agents: IndexMap<String, PresetAgent>,
}

fn default_version() -> String {
    "0.0.0".to_owned()
}

/// `POST /api/presets/preview`. The file itself, or where to fetch it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(tag = "from", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum PresetPreviewRequest {
    /// The file's own text.
    Text {
        /// YAML.
        text: String,
    },
    /// An `https` address that answers with it.
    Url {
        /// Where it is.
        url: String,
    },
}

/// What installing it would write.
///
/// Both halves are ready to send back, and that is the whole of installing: what
/// was reviewed is what is saved. `environment` goes first, to
/// `PUT /api/environments/:name`, because an agent may not name one that is not
/// there. `agents` is `agents.list` in `PATCH /api/settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Validate)]
#[serde(rename_all = "camelCase")]
#[garde(allow_unvalidated)]
pub struct PresetPreviewResponse {
    /// The file as it was read.
    #[garde(dive)]
    pub preset: Preset,
    /// Agent id to the complete entry it would become.
    #[garde(custom(crate::json::validate_map_values))]
    pub agents: IndexMap<String, AgentEntry>,
    /// Ids this install already uses. Installing replaces those agents.
    pub conflicts: Vec<String>,
    /// The definition its container would be installed as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[garde(dive)]
    pub environment: Option<EnvironmentDefinition>,
    /// Whether a different environment already has that name.
    pub replaces_environment: bool,
}
