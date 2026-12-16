//! vflt-runner: the `Runner` trait and the runners that ship with vflt.
//!
//! A runner executes one agent turn as a child process. `claude` (headless
//! Claude Code) is the default; `agy` (Antigravity) and `gemini` (Gemini CLI)
//! drive Google's agents the same way; `shell`-style runners spawn any command
//! template, split shlex-style and executed directly (never through a shell).
//!
//! A runner is named in a profile and defined in the registry (see
//! `registry`): the same kind can be defined more than once, so `local` can
//! be Claude Code pointed at a model served on this machine while `claude`
//! stays the hosted one.

pub mod agy;
pub mod claude;
pub mod gemini;
pub mod process;
pub mod registry;
pub mod shell;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use vflt_core::profile::{Budget, Policy};

pub use agy::AgyRunner;
pub use claude::ClaudeRunner;
pub use gemini::GeminiRunner;
pub use registry::{Registry, RunnerConfig};
pub use shell::ShellRunner;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Availability {
    Available { path: PathBuf },
    Missing { reason: String },
}

impl Availability {
    pub fn is_available(&self) -> bool {
        matches!(self, Availability::Available { .. })
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    /// Appended to the runner's own system prompt (profile prompt + guide).
    pub system_prompt: String,
    /// The turn's instruction (item spec, notes, context).
    pub prompt: String,
    pub cwd: PathBuf,
    /// Private scratch space for the turn (prompt files and the like). Never
    /// the workspace itself, which may be shared with other agents.
    pub scratch_dir: PathBuf,
    /// Directories the runner may touch beyond `cwd`.
    pub extra_dirs: Vec<PathBuf>,
    /// Model to run, when the runner can choose one.
    pub model: Option<String>,
    pub policy: Policy,
    pub budget: Budget,
    /// Environment variables for the child (VFLT_ITEM, VFLT_COLLECTIVE, ...).
    pub env: Vec<(String, String)>,
    /// Where to mirror the raw transcript (jsonl for claude, stdout for shell).
    pub log_path: Option<PathBuf>,
    /// Resume a prior session when the runner supports it.
    pub session: Option<String>,
    /// A command the runner's child is spawned through (a sandbox, a
    /// container entry): its argv comes first and the runner's own follows,
    /// so the launcher decides what the turn can reach. Empty: spawn the
    /// runner directly. It sees the turn's whole environment (`VFLT_*`).
    pub launcher: Vec<String>,
}

impl RunRequest {
    /// The argv to spawn for the runner's own `argv`: through the launcher
    /// when the turn has one.
    pub fn launched(&self, argv: Vec<String>) -> Vec<String> {
        if self.launcher.is_empty() {
            return argv;
        }
        let mut out = self.launcher.clone();
        out.extend(argv);
        out
    }

    /// The system prompt and the turn's prompt as one text, for runners that
    /// take a single instruction.
    pub fn joined_prompt(&self) -> String {
        if self.system_prompt.trim().is_empty() {
            return self.prompt.clone();
        }
        format!(
            "{}\n\n---\n\n{}",
            self.system_prompt.trim_end(),
            self.prompt
        )
    }
}

/// The turn's environment with a runner's own on top: a name the runner sets
/// replaces the turn's.
pub(crate) fn overlay_env(
    base: &[(String, String)],
    over: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = base
        .iter()
        .filter(|(k, _)| !over.iter().any(|(o, _)| o == k))
        .cloned()
        .collect();
    out.extend(over.iter().cloned());
    out
}

/// What an unmetered runner reports as its cost. Its turns are not billed,
/// so there is no amount; but a turn that errored before the model said
/// anything did no work, and reports exactly nothing, which is how the agent
/// loop tells a broken runner (an endpoint that is down) from a turn that
/// tried and failed.
pub(crate) fn unmetered_cost(is_error: bool, said_anything: bool) -> Option<f64> {
    (is_error && !said_anything).then_some(0.0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionDenial {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub input: serde_json::Value,
    /// The check gave no verdict (it was unavailable): a transient outage of
    /// the check, not a judgment about the action.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_verdict: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunOutcome {
    pub result_text: String,
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
    pub num_turns: Option<u32>,
    pub permission_denials: Vec<PermissionDenial>,
    pub exit_code: i32,
    pub timed_out: bool,
    pub is_error: bool,
    /// Last few hundred lines of assistant text, for notes on failure.
    pub transcript_tail: String,
}

pub trait Runner: Send + Sync {
    fn name(&self) -> &str;
    fn available(&self) -> anyhow::Result<Availability>;
    fn run(&self, req: RunRequest) -> anyhow::Result<RunOutcome>;
}
