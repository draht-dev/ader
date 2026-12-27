//! The part of every request that must stay byte-identical across the turns of a task (and,
//! per config, across tasks): the tool definition and the system blocks. Nothing dynamic
//! may be added here; see the prompt-caching rules in draht-dev/ader#6.

use std::borrow::Cow;

use ader_config::Config;
use ader_llm::{SystemBlock, Tool};
use ader_tools::{SanitizedCatalog, Source};
use serde_json::json;
use sha2::{Digest, Sha256};

pub const TOOL_NAME: &str = "codemode";
/// Tool description. Versioned as a file so a variant can be measured against it.
pub const CODEMODE: &str = include_str!("../prompts/codemode.md");
/// Appended to the description when `hooks.hint` is on.
pub const HINT: &str = include_str!("../prompts/codemode-hint.md");
pub const SYSTEM: &str = include_str!("../prompts/system.md");
/// One more rule in the work style of [`SYSTEM`] when the project has a code graph.
pub const CODE_GRAPH: &str = include_str!("../prompts/code-graph.md");
/// The rule that [`CODE_GRAPH`] comes before.
const AFTER_CODE_GRAPH: &str = "- Make the smallest change";

pub fn tool_description(hint: bool) -> String {
    if hint {
        format!("{CODEMODE}{HINT}")
    } else {
        CODEMODE.to_owned()
    }
}

fn system(catalog: &SanitizedCatalog) -> Cow<'static, str> {
    if catalog.entries().iter().any(|entry| entry.source == Source::Code) {
        SYSTEM.replacen(AFTER_CODE_GRAPH, &format!("{CODE_GRAPH}{AFTER_CODE_GRAPH}"), 1).into()
    } else {
        SYSTEM.into()
    }
}

/// Tool and system blocks of a task, with a hash to compare them between turns and runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Prefix {
    pub tool: Tool,
    /// Block 1: static per version and declaration budget. Block 2: static per project config.
    /// Both carry a cache breakpoint.
    pub system: Vec<SystemBlock>,
    /// SHA-256 (hex) over the serialized tool and system blocks.
    pub hash: String,
}

impl Prefix {
    /// The prefix of a task that has the built-in tools only.
    pub fn new(config: &Config) -> Self {
        Self::with_catalog(config, &SanitizedCatalog::builtin_for(config))
    }

    /// The prefix for `catalog`: byte-identical for the same tools, however they were registered.
    pub fn with_catalog(config: &Config, catalog: &SanitizedCatalog) -> Self {
        Self::with_project(config, catalog, "")
    }

    /// Like [`Prefix::with_catalog`], with `project` (see [`crate::ProjectContext::prompt_section`], already
    /// redacted) at the end of the config part. Empty text changes nothing.
    pub fn with_project(config: &Config, catalog: &SanitizedCatalog, project: &str) -> Self {
        let tool = Tool {
            name: TOOL_NAME.to_owned(),
            description: tool_description(config.hooks.hint),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Body of an async JavaScript function; return or text() what you need to see."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            }),
        };
        let types = catalog.declarations(config.budget.declaration_tokens);
        let system = vec![
            SystemBlock { text: format!("{}\n{types}", system(catalog)), cache: true },
            SystemBlock { text: config.prompt_section() + project, cache: true },
        ];
        let hash = hash(&tool, &system);
        Self { tool, system, hash }
    }
}

fn hash(tool: &Tool, system: &[SystemBlock]) -> String {
    let serialized = json!({
        "tool": {"name": tool.name, "description": tool.description, "input_schema": tool.input_schema},
        "system": system.iter().map(|b| json!({"text": b.text, "cache": b.cache})).collect::<Vec<_>>(),
    })
    .to_string();
    Sha256::digest(serialized.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}
