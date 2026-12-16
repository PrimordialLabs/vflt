//! Headless Gemini CLI runner: `gemini -p` with stream-json output.
//!
//! The CLI reads its input from stdin and appends the `-p` text to it, so the
//! turn's system prompt and prompt go in on stdin and `-p` only says to act on
//! them. The permission mode maps onto `--approval-mode`; a headless run
//! cannot answer a confirmation, so `auto` is `yolo` here and a collective
//! that wants the turn fenced in runs it through a launcher. Tool lists and
//! classifier rules have no counterpart.

use anyhow::{Context, Result};
use serde_json::Value;
use vflt_core::profile::PermissionMode;

use crate::process::{run_capture, tail};
use crate::{overlay_env, unmetered_cost, Availability, RunOutcome, RunRequest, Runner};

const ACT: &str = "Carry out the instructions above.";

#[derive(Debug, Clone)]
pub struct GeminiRunner {
    pub name: String,
    /// Program name or path; `gemini` by default.
    pub program: String,
    /// Extra args appended verbatim.
    pub extra_args: Vec<String>,
    /// Environment for the child, over the turn's own (`GEMINI_API_KEY`, ...).
    pub env: Vec<(String, String)>,
    /// The model when neither the agent nor the profile names one.
    pub default_model: Option<String>,
}

impl Default for GeminiRunner {
    fn default() -> Self {
        GeminiRunner {
            name: "gemini".to_string(),
            program: "gemini".to_string(),
            extra_args: vec![],
            env: vec![],
            default_model: None,
        }
    }
}

impl GeminiRunner {
    /// Build the argv (without the program). The prompts go on stdin.
    pub fn argv(&self, req: &RunRequest) -> Vec<String> {
        let approval = match req.policy.permission_mode {
            PermissionMode::Plan => "plan",
            PermissionMode::AcceptEdits => "auto_edit",
            PermissionMode::Manual | PermissionMode::DontAsk => "default",
            PermissionMode::Auto | PermissionMode::BypassPermissions => "yolo",
        };
        let mut a: Vec<String> = vec![
            "--output-format".into(),
            "stream-json".into(),
            // The workspace is the collective's own; nobody is there to be asked.
            "--skip-trust".into(),
            "--approval-mode".into(),
            approval.into(),
        ];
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
            a.push("--include-directories".into());
            a.push(d.to_string_lossy().into_owned());
        }
        if let Some(s) = &req.session {
            a.push("--resume".into());
            a.push(s.clone());
        }
        a.extend(self.extra_args.iter().cloned());
        a.push("--prompt".into());
        a.push(ACT.into());
        a
    }
}

impl Runner for GeminiRunner {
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
        let program = which::which(&self.program)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| self.program.clone());
        let mut argv = vec![program];
        argv.extend(self.argv(&req));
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
        let captured = run_capture(
            &argv,
            &req.cwd,
            &env,
            &req.joined_prompt(),
            req.budget.wall_clock(),
            |line| {
                if let Some(f) = log.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(f, "{line}");
                }
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    fold.absorb(&v, &mut outcome);
                }
            },
        )?;
        fold.flush();

        outcome.exit_code = captured.exit_code;
        outcome.timed_out = captured.timed_out;
        if outcome.result_text.is_empty() {
            outcome.result_text = if fold.said.trim().is_empty() {
                // Nothing from the model: a refusal to start (no sign-in, a
                // bad flag) says why on stderr or as plain stdout.
                let err = captured.stderr.trim();
                if err.is_empty() {
                    captured.lines.join("\n").trim().to_string()
                } else {
                    err.to_string()
                }
            } else {
                fold.said.trim().to_string()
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

/// The stream folded into a transcript and the final answer: assistant text
/// arrives in deltas and the result event carries no text of its own, so the
/// answer is what the assistant said after its last tool call.
#[derive(Default)]
struct Fold {
    lines: Vec<String>,
    pending: String,
    /// Assistant text since the last tool call.
    said: String,
    turns: u32,
    model_spoke: bool,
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
        match v.get("type").and_then(Value::as_str) {
            Some("init") => {
                out.session_id = v
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("message") if v.get("role").and_then(Value::as_str) == Some("assistant") => {
                self.model_spoke = true;
                if let Some(t) = v.get("content").and_then(Value::as_str) {
                    self.pending.push_str(t);
                    self.said.push_str(t);
                }
            }
            Some("tool_use") => {
                self.model_spoke = true;
                self.flush();
                self.said.clear();
                self.turns += 1;
                let name = v.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
                let input = v
                    .get("parameters")
                    .map(|p| p.to_string())
                    .unwrap_or_default();
                let short: String = input.chars().take(160).collect();
                self.lines.push(format!("[tool_use {name}] {short}"));
            }
            Some("error") => {
                if let Some(m) = v.get("message").and_then(Value::as_str) {
                    self.flush();
                    self.lines.push(format!("[error] {m}"));
                }
            }
            Some("result") => {
                self.finished = true;
                self.flush();
                out.num_turns = Some(self.turns + 1);
                let status = v.get("status").and_then(Value::as_str).unwrap_or("");
                out.is_error = status != "success";
                if out.is_error {
                    out.result_text = v
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("gemini ended with status {status}"));
                } else {
                    out.result_text = self.said.trim().to_string();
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
    use vflt_core::profile::Policy;

    fn req(mode: PermissionMode) -> RunRequest {
        RunRequest {
            system_prompt: "sys".into(),
            prompt: "do it".into(),
            cwd: PathBuf::from("ws"),
            extra_dirs: vec![PathBuf::from("board")],
            policy: Policy {
                permission_mode: mode,
                ..Policy::default()
            },
            ..RunRequest::default()
        }
    }

    #[test]
    fn argv_maps_mode_model_and_directories() {
        let r = GeminiRunner::default();
        let a = r.argv(&req(PermissionMode::Auto));
        let s = a.join(" ");
        assert!(s.starts_with("--output-format stream-json --skip-trust --approval-mode yolo"));
        assert!(s.contains("--include-directories board"));
        assert!(!s.contains("--model"));
        assert_eq!(a[a.len() - 2], "--prompt");
        for (mode, want) in [
            (PermissionMode::Plan, "plan"),
            (PermissionMode::AcceptEdits, "auto_edit"),
            (PermissionMode::Manual, "default"),
        ] {
            let s = r.argv(&req(mode)).join(" ");
            assert!(s.contains(&format!("--approval-mode {want}")), "{s}");
        }
        let mut q = req(PermissionMode::Auto);
        q.model = Some("gemini-pro".into());
        assert!(r.argv(&q).join(" ").contains("--model gemini-pro"));
    }

    /// The event shapes the CLI declares for `--output-format stream-json`.
    #[test]
    fn the_answer_is_what_was_said_after_the_last_tool_call() {
        let mut out = RunOutcome::default();
        let mut f = Fold::default();
        for v in [
            json!({"type":"init","session_id":"s-1","model":"gemini-pro"}),
            json!({"type":"message","role":"user","content":"do it"}),
            json!({"type":"message","role":"assistant","content":"Looking","delta":true}),
            json!({"type":"message","role":"assistant","content":" around.\n","delta":true}),
            json!({"type":"tool_use","tool_name":"run_shell_command","tool_id":"t1","parameters":{"command":"vflt item complete vf-1"}}),
            json!({"type":"tool_result","tool_id":"t1","status":"success","output":"ok"}),
            json!({"type":"message","role":"assistant","content":"Fin","delta":true}),
            json!({"type":"message","role":"assistant","content":"ished.","delta":true}),
            json!({"type":"result","status":"success","stats":{"total_tokens":120}}),
        ] {
            f.absorb(&v, &mut out);
        }
        assert_eq!(out.result_text, "Finished.");
        assert_eq!(out.session_id.as_deref(), Some("s-1"));
        assert_eq!(out.num_turns, Some(2));
        assert!(!out.is_error && f.finished && f.model_spoke);
        assert_eq!(
            f.lines,
            vec![
                "Looking around.",
                r#"[tool_use run_shell_command] {"command":"vflt item complete vf-1"}"#,
                "Finished."
            ]
        );
    }

    #[test]
    fn an_error_result_carries_its_message() {
        let mut out = RunOutcome::default();
        let mut f = Fold::default();
        f.absorb(
            &json!({"type":"result","status":"error","error":{"type":"AUTH","message":"no credentials"}}),
            &mut out,
        );
        assert!(out.is_error);
        assert_eq!(out.result_text, "no credentials");
        assert_eq!(unmetered_cost(out.is_error, f.model_spoke), Some(0.0));
    }
}
