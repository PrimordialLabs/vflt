//! Headless Antigravity runner: `agy --print` with stream-json output.
//!
//! `agy` takes one instruction and no separate system prompt, so the turn's
//! system prompt and prompt go in together. A long instruction is left in the
//! turn's scratch directory and the agent is pointed at the file, which keeps
//! the command line short whatever the item's spec weighs.
//!
//! The policy maps as far as `agy` has the notion: the permission mode onto
//! `--mode` (or `--dangerously-skip-permissions`), extra directories onto
//! `--add-dir`. Tool lists and classifier rules have no counterpart; a
//! collective that needs them enforced runs its turns through a launcher.

use anyhow::{Context, Result};
use serde_json::Value;
use vflt_core::profile::PermissionMode;

use crate::process::{run_capture, tail};
use crate::{overlay_env, unmetered_cost, Availability, RunOutcome, RunRequest, Runner};

/// An instruction longer than this goes by file instead of on the command line.
const INLINE_PROMPT_MAX: usize = 48 * 1024;

#[derive(Debug, Clone)]
pub struct AgyRunner {
    pub name: String,
    /// Program name or path; `agy` by default.
    pub program: String,
    /// Extra args appended verbatim, before the prompt.
    pub extra_args: Vec<String>,
    /// Environment for the child, over the turn's own.
    pub env: Vec<(String, String)>,
    /// The model when neither the agent nor the profile names one.
    pub default_model: Option<String>,
}

impl Default for AgyRunner {
    fn default() -> Self {
        AgyRunner {
            name: "agy".to_string(),
            program: "agy".to_string(),
            extra_args: vec![],
            env: vec![],
            default_model: None,
        }
    }
}

impl AgyRunner {
    /// Build the argv (without the program). `instruction` is what the agent
    /// is told: the prompt itself, or a pointer to the file holding it.
    pub fn argv(&self, req: &RunRequest, instruction: &str) -> Vec<String> {
        let mut a: Vec<String> = vec!["--output-format".into(), "stream-json".into()];
        match req.policy.permission_mode {
            PermissionMode::BypassPermissions => a.push("--dangerously-skip-permissions".into()),
            PermissionMode::Plan => a.extend(["--mode".into(), "plan".into()]),
            PermissionMode::AcceptEdits => a.extend(["--mode".into(), "accept-edits".into()]),
            PermissionMode::Auto | PermissionMode::DontAsk | PermissionMode::Manual => {
                a.extend(["--mode".into(), "auto".into()])
            }
        }
        let model = req
            .model
            .as_deref()
            .or(self.default_model.as_deref())
            .filter(|m| !m.trim().is_empty());
        if let Some(m) = model {
            a.push("--model".into());
            a.push(m.to_string());
        }
        for d in &req.extra_dirs {
            a.push("--add-dir".into());
            a.push(d.to_string_lossy().into_owned());
        }
        if let Some(s) = &req.session {
            a.push("--conversation".into());
            a.push(s.clone());
        }
        a.extend(self.extra_args.iter().cloned());
        // Attached to the flag: `-p` followed by a separate argument would
        // take whatever comes next as its prompt.
        a.push(format!("-p={instruction}"));
        a
    }
}

impl Runner for AgyRunner {
    fn name(&self) -> &str {
        &self.name
    }

    fn available(&self) -> Result<Availability> {
        Ok(match which::which(&self.program) {
            Ok(path) => Availability::Available { path },
            Err(e) => Availability::Missing {
                reason: format!("{} not found on PATH: {e}", self.program),
            },
        })
    }

    fn run(&self, req: RunRequest) -> Result<RunOutcome> {
        std::fs::create_dir_all(&req.cwd)
            .with_context(|| format!("creating {}", req.cwd.display()))?;
        std::fs::create_dir_all(&req.scratch_dir)
            .with_context(|| format!("creating {}", req.scratch_dir.display()))?;
        let prompt = req.joined_prompt();
        let prompt_path = req.scratch_dir.join("prompt.md");
        let instruction = if prompt.len() > INLINE_PROMPT_MAX {
            std::fs::write(&prompt_path, &prompt).context("writing prompt file")?;
            format!(
                "Your instructions for this turn are in the file {}. Read all of it now, then carry them out exactly.",
                prompt_path.display()
            )
        } else {
            prompt
        };

        let program = which::which(&self.program)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.program.clone());
        let mut argv = vec![program];
        argv.extend(self.argv(&req, &instruction));
        let argv = req.launched(argv);
        let env = overlay_env(&req.env, &self.env);

        let mut log = match &req.log_path {
            Some(p) => {
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)?;
                }
                Some(std::fs::File::create(p)?)
            }
            None => None,
        };

        let mut outcome = RunOutcome::default();
        let mut fold = Fold::default();
        let captured = run_capture(&argv, &req.cwd, &env, "", req.budget.wall_clock(), |line| {
            if let Some(f) = log.as_mut() {
                use std::io::Write;
                let _ = writeln!(f, "{line}");
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                fold.absorb(&v, &mut outcome);
            }
        })?;
        let _ = std::fs::remove_file(&prompt_path);
        fold.flush();

        outcome.exit_code = captured.exit_code;
        outcome.timed_out = captured.timed_out;
        if outcome.result_text.is_empty() {
            // No result event: a refusal to start (a bad flag, no sign-in)
            // says why on stderr or as plain stdout.
            let said = captured.stderr.trim();
            outcome.result_text = if said.is_empty() {
                captured.lines.join("\n").trim().to_string()
            } else {
                said.to_string()
            };
        }
        if captured.exit_code != 0 || captured.timed_out || !fold.finished {
            outcome.is_error = true;
        }
        outcome.cost_usd = unmetered_cost(outcome.is_error, fold.model_spoke);
        outcome.transcript_tail = tail(&fold.lines, 60);
        Ok(outcome)
    }
}

/// The stream folded into a transcript: response text arrives in deltas, a
/// line at a time or less, and is kept whole until its step is done.
#[derive(Default)]
struct Fold {
    lines: Vec<String>,
    pending: String,
    /// A model response or a tool call was seen: the model was reached.
    model_spoke: bool,
    /// A result event closed the turn.
    finished: bool,
}

impl Fold {
    fn flush(&mut self) {
        if !self.pending.trim().is_empty() {
            self.lines.extend(self.pending.lines().map(str::to_string));
        }
        self.pending.clear();
    }

    fn absorb(&mut self, v: &Value, out: &mut RunOutcome) {
        match v.get("event").and_then(Value::as_str) {
            Some("init") => {
                out.session_id = v
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("step_update") => {
                let Some(su) = v.get("step_update") else {
                    return;
                };
                let done = su.get("state").and_then(Value::as_str) == Some("DONE");
                match su.get("step_type").and_then(Value::as_str) {
                    Some("agent_response") => {
                        self.model_spoke = true;
                        if let Some(t) = su.get("text_delta").and_then(Value::as_str) {
                            self.pending.push_str(t);
                        }
                        if done {
                            self.flush();
                        }
                    }
                    Some("tool") if done => {
                        self.model_spoke = true;
                        self.flush();
                        let name = su
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let input = su
                            .pointer("/tool_info/parameters")
                            .map(|p| p.to_string())
                            .unwrap_or_default();
                        let short: String = input.chars().take(160).collect();
                        self.lines.push(format!("[tool_use {name}] {short}"));
                    }
                    _ => {}
                }
            }
            Some("result") => {
                self.finished = true;
                let Some(r) = v.get("result") else {
                    return;
                };
                if let Some(t) = r.get("response").and_then(Value::as_str) {
                    out.result_text = t.trim_end().to_string();
                }
                if let Some(id) = r.get("conversation_id").and_then(Value::as_str) {
                    out.session_id = Some(id.to_string());
                }
                out.num_turns = r.get("num_turns").and_then(Value::as_u64).map(|n| n as u32);
                let status = r.get("status").and_then(Value::as_str).unwrap_or("");
                out.is_error = !status.eq_ignore_ascii_case("success");
                if out.is_error && out.result_text.is_empty() {
                    out.result_text = r
                        .get("error")
                        .map(|e| match e.as_str() {
                            Some(s) => s.to_string(),
                            None => e.to_string(),
                        })
                        .unwrap_or_else(|| format!("agy ended with status {status}"));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use vflt_core::profile::{Budget, Policy};

    fn req(mode: PermissionMode) -> RunRequest {
        RunRequest {
            system_prompt: "You are the coder.".into(),
            prompt: "do it".into(),
            cwd: PathBuf::from("ws"),
            scratch_dir: PathBuf::from("scratch"),
            extra_dirs: vec![PathBuf::from("board")],
            model: None,
            policy: Policy {
                permission_mode: mode,
                ..Policy::default()
            },
            budget: Budget::default(),
            ..RunRequest::default()
        }
    }

    #[test]
    fn argv_maps_mode_model_and_directories() {
        let r = AgyRunner {
            default_model: Some("gemini-flash".into()),
            ..AgyRunner::default()
        };
        let a = r.argv(&req(PermissionMode::Auto), "go");
        let s = a.join(" ");
        assert!(s.starts_with("--output-format stream-json --mode auto"));
        assert!(s.contains("--model gemini-flash"));
        assert!(s.contains("--add-dir board"));
        assert_eq!(a.last().unwrap(), "-p=go", "the prompt rides on its flag");

        let s = r.argv(&req(PermissionMode::Plan), "go").join(" ");
        assert!(s.contains("--mode plan"));
        let s = r.argv(&req(PermissionMode::AcceptEdits), "go").join(" ");
        assert!(s.contains("--mode accept-edits"));
        let a = r.argv(&req(PermissionMode::BypassPermissions), "go");
        assert!(a.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!a.contains(&"--mode".to_string()));

        let mut q = req(PermissionMode::Auto);
        q.model = Some("picked".into());
        q.session = Some("c1".into());
        let s = r.argv(&q, "go").join(" ");
        assert!(s.contains("--model picked") && !s.contains("gemini-flash"));
        assert!(s.contains("--conversation c1"));
    }

    #[test]
    fn one_instruction_carries_both_prompts() {
        let p = req(PermissionMode::Auto).joined_prompt();
        assert!(p.starts_with("You are the coder."));
        assert!(p.ends_with("do it"));
    }

    /// The events of a real `agy --print --output-format stream-json` turn
    /// that ran one command and answered.
    #[test]
    fn a_turn_is_folded_from_its_stream() {
        let mut out = RunOutcome::default();
        let mut f = Fold::default();
        for v in [
            json!({"event":"init","conversation_id":"c-1","init":{"model":"m","cwd":"/w","tools":["run_command"]}}),
            json!({"event":"step_update","step_update":{"conversation_id":"c-1","step_index":0,"state":"DONE","step_type":"user_input"}}),
            json!({"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":10101,"output_tokens":40}}}),
            json!({"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"vflt item complete vf-1"}}}}),
            json!({"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"vflt item complete vf-1"},"output":"ok"}}}),
            json!({"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"all "}}),
            json!({"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"done\n"}}),
            json!({"event":"result","result":{"conversation_id":"c-1","status":"SUCCESS","response":"all done\n","num_turns":1,"usage":{"total_tokens":12316}}}),
        ] {
            f.absorb(&v, &mut out);
        }
        f.flush();
        assert_eq!(out.result_text, "all done");
        assert_eq!(out.session_id.as_deref(), Some("c-1"));
        assert_eq!(out.num_turns, Some(1));
        assert!(!out.is_error);
        assert!(f.finished && f.model_spoke);
        assert_eq!(
            f.lines,
            vec![
                r#"[tool_use run_command] {"CommandLine":"vflt item complete vf-1"}"#,
                "all done"
            ],
            "the tool call is listed once, deltas are joined into lines"
        );
    }

    #[test]
    fn a_failed_result_is_an_error_with_its_reason() {
        let mut out = RunOutcome::default();
        let mut f = Fold::default();
        f.absorb(
            &json!({"event":"result","result":{"status":"ERROR","error":"quota exhausted"}}),
            &mut out,
        );
        assert!(out.is_error);
        assert_eq!(out.result_text, "quota exhausted");
        assert!(!f.model_spoke, "the model was never reached");
        assert_eq!(unmetered_cost(out.is_error, f.model_spoke), Some(0.0));
    }
}
