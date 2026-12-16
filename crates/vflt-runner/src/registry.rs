//! Runner lookup by name.
//!
//! Three kinds are built in and answer to their own names with no
//! configuration: `claude` (headless Claude Code), `agy` (Antigravity) and
//! `gemini` (Gemini CLI). `shell` runs the profile's `runner_command`.
//!
//! Any other name, or a built-in to be set up differently, is a definition:
//!
//! ```toml
//! [runners.codex]                      # a command template (kind `shell`)
//! command = "codex exec --full-auto"
//!
//! [runners.local]                      # Claude Code against a model served here
//! kind    = "claude"
//! model   = "glm-flash"
//! metered = false                      # not billed: no cost is recorded
//! env     = { ANTHROPIC_BASE_URL = "http://127.0.0.1:8080", ANTHROPIC_AUTH_TOKEN = "local" }
//!
//! [runners.architect]                  # one Google model, by name
//! kind  = "agy"
//! model = "gemini-pro"
//! ```
//!
//! Definitions are read from the user config file
//! `<config_dir>/vflt/config.toml` and then from `runners.toml` at the
//! collective root, whose definitions win: a board can say what `local`
//! means for its own work whoever runs the agent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{AgyRunner, ClaudeRunner, GeminiRunner, Runner, ShellRunner};

/// The file at a collective root holding its own runner definitions.
pub const COLLECTIVE_RUNNERS: &str = "runners.toml";

/// The kinds a definition can be, which are also the built-in runner names.
const KINDS: [&str; 4] = ["claude", "agy", "gemini", "shell"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerConfig {
    /// What drives it: `claude`, `agy`, `gemini` or `shell`. Unset: `shell`
    /// when `command` is given, else the definition's own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `shell`: the command template.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// Other kinds: the program, when it is not the kind's own name on PATH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// Other kinds: extra arguments, appended verbatim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// The model when neither the agent nor the profile names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Environment for the child, over the turn's own (an endpoint, a token).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// False when turns are not billed (a model served locally): no cost is
    /// recorded, and no spend cap applies.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub metered: bool,
}

fn yes() -> bool {
    true
}

fn is_yes(b: &bool) -> bool {
    *b
}

impl Default for RunnerConfig {
    fn default() -> Self {
        RunnerConfig {
            kind: None,
            command: String::new(),
            program: None,
            args: vec![],
            model: None,
            env: BTreeMap::new(),
            metered: true,
        }
    }
}

impl RunnerConfig {
    fn env(&self) -> Vec<(String, String)> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserConfig {
    #[serde(default)]
    pub runners: BTreeMap<String, RunnerConfig>,
    /// Override the program used by the claude runner (name or path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_program: Option<String>,
    #[serde(default)]
    pub claude_extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub config: UserConfig,
}

impl Registry {
    pub fn config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("vflt").join("config.toml"))
    }

    /// Load the user config if present; an absent file is an empty config.
    pub fn load() -> Result<Self> {
        let Some(path) = Self::config_path() else {
            return Ok(Registry::default());
        };
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Registry {
                config: toml::from_str(&text)
                    .with_context(|| format!("parsing {}", path.display()))?,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// The registry for a collective: the user config, then the collective's
    /// own `runners.toml` on top, definition by definition.
    pub fn load_for(collective_root: &Path) -> Result<Self> {
        let mut reg = Self::load()?;
        reg.overlay(Self::load_from(&collective_root.join(COLLECTIVE_RUNNERS))?);
        Ok(reg)
    }

    /// Put `over`'s definitions on top of these.
    pub fn overlay(&mut self, over: Registry) {
        self.config.runners.extend(over.config.runners);
        if over.config.claude_program.is_some() {
            self.config.claude_program = over.config.claude_program;
        }
        if !over.config.claude_extra_args.is_empty() {
            self.config.claude_extra_args = over.config.claude_extra_args;
        }
    }

    /// Resolve a runner. `profile_command` is the profile's `runner_command`,
    /// used for the built-in `shell` runner or to override a named runner.
    pub fn get(&self, name: &str, profile_command: Option<&str>) -> Result<Box<dyn Runner>> {
        let defined = self.config.runners.get(name);
        if name == "shell" && defined.is_none() {
            return match profile_command {
                Some(cmd) => Ok(Box::new(ShellRunner::new("shell", cmd))),
                None => bail!("runner `shell` needs `runner_command` in the profile"),
            };
        }
        if let Some(cmd) = profile_command {
            if !KINDS.contains(&name) {
                return Ok(Box::new(ShellRunner::new(name, cmd)));
            }
        }
        match defined {
            Some(rc) => self.build(name, rc),
            None if KINDS.contains(&name) => self.build(name, &RunnerConfig::default()),
            None => bail!(
                "unknown runner `{name}`; built-ins are `claude`, `agy`, `gemini` and `shell`, others are defined in {} or in {COLLECTIVE_RUNNERS} at the collective root",
                Self::config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "the vflt config".into())
            ),
        }
    }

    fn build(&self, name: &str, rc: &RunnerConfig) -> Result<Box<dyn Runner>> {
        let kind = match rc.kind.as_deref() {
            Some(k) => k,
            None if !rc.command.trim().is_empty() => "shell",
            None => name,
        };
        Ok(match kind {
            "claude" => {
                let mut extra_args = self.config.claude_extra_args.clone();
                extra_args.extend(rc.args.iter().cloned());
                Box::new(ClaudeRunner {
                    name: name.to_string(),
                    program: rc
                        .program
                        .clone()
                        .or_else(|| self.config.claude_program.clone())
                        .unwrap_or_else(|| "claude".into()),
                    extra_args,
                    env: rc.env(),
                    default_model: rc.model.clone(),
                    metered: rc.metered,
                })
            }
            "agy" => Box::new(AgyRunner {
                name: name.to_string(),
                program: rc.program.clone().unwrap_or_else(|| "agy".into()),
                extra_args: rc.args.clone(),
                env: rc.env(),
                default_model: rc.model.clone(),
            }),
            "gemini" => Box::new(GeminiRunner {
                name: name.to_string(),
                program: rc.program.clone().unwrap_or_else(|| "gemini".into()),
                extra_args: rc.args.clone(),
                env: rc.env(),
                default_model: rc.model.clone(),
            }),
            "shell" => {
                if rc.command.trim().is_empty() {
                    bail!("runner `{name}` is of kind `shell` and needs a `command`");
                }
                Box::new(ShellRunner {
                    env: rc.env(),
                    default_model: rc.model.clone(),
                    ..ShellRunner::new(name, rc.command.clone())
                })
            }
            other => bail!(
                "runner `{name}` has unknown kind `{other}`; kinds are `claude`, `agy`, `gemini` and `shell`"
            ),
        })
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = KINDS.iter().map(|k| k.to_string()).collect();
        for k in self.config.runners.keys() {
            if !v.contains(k) {
                v.push(k.clone());
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_builtins_and_custom() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(
            &p,
            "[runners.codex]\ncommand = \"codex exec --full-auto\"\n",
        )
        .unwrap();
        let r = Registry::load_from(&p).unwrap();
        assert_eq!(r.get("claude", None).unwrap().name(), "claude");
        assert_eq!(r.get("agy", None).unwrap().name(), "agy");
        assert_eq!(r.get("gemini", None).unwrap().name(), "gemini");
        assert_eq!(r.get("codex", None).unwrap().name(), "codex");
        assert_eq!(r.get("shell", Some("echo hi")).unwrap().name(), "shell");
        assert!(r.get("shell", None).is_err());
        assert!(r.get("nope", None).is_err());
        assert_eq!(r.names(), vec!["claude", "agy", "gemini", "shell", "codex"]);
        let empty = Registry::load_from(&tmp.path().join("missing.toml")).unwrap();
        assert!(empty.config.runners.is_empty());
    }

    #[test]
    fn a_definition_names_its_kind_and_carries_its_setup() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.toml");
        std::fs::write(
            &p,
            r#"
[runners.local]
kind    = "claude"
model   = "served-here"
metered = false
env     = { ANTHROPIC_BASE_URL = "http://127.0.0.1:8080" }

[runners.architect]
kind  = "agy"
model = "gemini-pro"

[runners.gemini]            # a name that was always free to be a template
command = "my-gemini-wrapper --go"

[runners.odd]
kind = "telepathy"
"#,
        )
        .unwrap();
        let r = Registry::load_from(&p).unwrap();
        assert_eq!(r.get("local", None).unwrap().name(), "local");
        assert_eq!(r.get("architect", None).unwrap().name(), "architect");
        // The definition wins over the built-in of the same name.
        let g = r.get("gemini", None).unwrap();
        assert_eq!(g.name(), "gemini");
        assert!(!g.available().unwrap().is_available());
        assert!(r.get("odd", None).is_err());
        let local = r.config.runners.get("local").unwrap();
        assert!(!local.metered);
        assert_eq!(local.model.as_deref(), Some("served-here"));
        assert!(r.config.runners.get("architect").unwrap().metered);
    }

    #[test]
    fn a_collective_defines_its_own_runners_over_the_users() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("config.toml");
        std::fs::write(
            &user,
            "claude_program = \"claude-beta\"\n[runners.local]\ncommand = \"users-local\"\n[runners.codex]\ncommand = \"codex exec\"\n",
        )
        .unwrap();
        let root = tmp.path().join("board");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(COLLECTIVE_RUNNERS),
            "[runners.local]\nkind = \"claude\"\nmodel = \"served-here\"\n",
        )
        .unwrap();
        let mut r = Registry::load_from(&user).unwrap();
        r.overlay(Registry::load_from(&root.join(COLLECTIVE_RUNNERS)).unwrap());
        let local = r.config.runners.get("local").unwrap();
        assert_eq!(local.kind.as_deref(), Some("claude"));
        assert!(local.command.is_empty(), "replaced whole, not merged");
        assert!(r.config.runners.contains_key("codex"));
        assert_eq!(r.config.claude_program.as_deref(), Some("claude-beta"));
    }
}
