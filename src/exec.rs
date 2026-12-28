//! The single remote-execution primitive every ESP-IDF operation goes through
//! (§2 of DESIGN.md), adjusted to the real SDK surface found in the v0.1.63
//! SDK: long-running commands stream through `start_stream` + a cancellable
//! task (each `report`/`wait` iteration renews the 60 s call budget), while
//! interactive commands (monitor/menuconfig) run in keyed terminals.

use crate::env::{self, IdfEnv};
use openidea_plugin::{Error, Project, host};

/// The plugin's output channel for command logs (1 MiB ring buffer in the IDE).
pub const OUTPUT_CHANNEL: &str = "esp-idf";

/// Result of a finished idf.py invocation.
#[derive(Clone, Debug, Default)]
pub struct ExecOutcome {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutcome {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    /// The raw error text shown in the dashboard's collapsible stderr box.
    pub fn error_text(&self) -> String {
        let stderr = self.stderr.trim();
        if stderr.is_empty() {
            format!("idf.py 退出码 {}（无标准错误输出）", self.status)
        } else {
            format!("idf.py 退出码 {}\n{}", self.status, stderr)
        }
    }
}

/// Live progress pushed back into the dashboard while a command runs.
pub struct ExecEvents<'a> {
    /// The web view (dashboard) to push `exec-state` messages to; may be empty
    /// for command-palette invocations.
    pub view: Option<&'a str>,
    /// The user-visible command line, e.g. `idf.py build`.
    pub command: String,
    /// Bytes appended since the last push; pushes are throttled.
    pushed_at: usize,
}

impl<'a> ExecEvents<'a> {
    pub fn new(view: Option<&'a str>, command: impl Into<String>) -> Self {
        Self { view, command: command.into(), pushed_at: 0 }
    }

    fn push(&mut self, out: &ExecOutcome, done: bool) {
        if let Some(view) = self.view
            && let Ok(text) = serde_json::to_string(&serde_json::json!({
                "v": 1,
                "op": "exec-state",
                "command": self.command,
                "phase": if done { "ok_or_fail" } else { "running" },
                "exitCode": if done { Some(out.status) } else { None },
                "stdoutTail": tail(&out.stdout, 8 * 1024),
                "stderrTail": tail(&out.stderr, 8 * 1024),
            }))
            && let Ok(()) = host::post_view_message(view, &text)
        {
        }
        self.pushed_at = out.stdout.len() + out.stderr.len();
    }

    fn maybe_push(&mut self, out: &ExecOutcome) {
        let total = out.stdout.len() + out.stderr.len();
        if total.saturating_sub(self.pushed_at) >= 2048 {
            self.push(out, false);
        }
    }

    /// A human-readable progress note (not command output), e.g. during an
    /// esp-clang download.
    pub fn push_notice(&mut self, text: &str) {
        if let Some(view) = self.view
            && let Ok(json) = serde_json::to_string(&serde_json::json!({
                "v": 1,
                "op": "exec-state",
                "command": self.command,
                "phase": "running",
                "message": text,
            }))
        {
            let _ = host::post_view_message(view, &json);
        }
    }
}

fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let start = s.len() - max;
    // do not cut inside a UTF-8 sequence
    let start = (start..s.len()).find(|i| s.is_char_boundary(*i)).unwrap_or(start);
    &s[start..]
}

/// Runs a wrapped command to completion, streaming output to the plugin's
/// output channel and (optionally) the dashboard view. Cancellable via the
/// IDE's background-task UI. Used by `run_idf` and the esp-clang installer.
#[allow(clippy::type_complexity)]
pub fn run_stream_command(
    project: &Project,
    cmd: &host::Command,
    task_title: &str,
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<ExecOutcome, Error> {
    let task = host::begin_task(task_title, true);
    let child = host::start_stream(cmd, Some(project), None)?;
    let mut out = ExecOutcome::default();
    loop {
        if task.is_cancelled() {
            let _ = child.kill();
            return Err(Error::Cancelled);
        }
        // 400 ms per iteration; each report renews the 60 s call budget.
        let chunk = child.wait(400)?;
        if !chunk.stdout.is_empty() {
            out.stdout.push_str(&chunk.stdout);
            let _ = host::output_append(OUTPUT_CHANNEL, &chunk.stdout);
        }
        if !chunk.stderr.is_empty() {
            out.stderr.push_str(&chunk.stderr);
            let _ = host::output_append(OUTPUT_CHANNEL, &chunk.stderr);
        }
        task.report(0, None, Some(if out.stderr.is_empty() { "running" } else { "running (stderr output)" }));
        if let Some(ev) = events.as_mut() {
            ev.maybe_push(&out);
        }
        if chunk.status.is_some() {
            out.status = chunk.status.unwrap_or(-1);
            if let Some(ev) = events.as_mut() {
                ev.push(&out, true);
            }
            break;
        }
    }
    Ok(out)
}

/// Runs `idf.py <args>` to completion through the ESP-IDF wrapper.
pub fn run_idf(
    project: &Project,
    env: &IdfEnv,
    idf_args: &[String],
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<ExecOutcome, Error> {
    let cmd = env::idf_command(env, idf_args);
    let title = format!("idf.py {}", idf_args.join(" "));
    run_stream_command(project, &cmd, &title, events)
}

/// Runs `idf.py monitor` / `idf.py menuconfig` in a keyed terminal (PTY), so
/// Ctrl-] and the menuconfig TUI work exactly like in a normal terminal.
pub fn open_idf_terminal(
    _project: &Project,
    env: &IdfEnv,
    key: &str,
    title: &str,
    idf_args: &[String],
) -> Result<(), Error> {
    let cmd = env::idf_command(env, idf_args);
    host::open_terminal_session(key, title, &cmd)?;
    Ok(())
}

/// Detects the first USB/ACM serial device on the project machine.
#[allow(dead_code)]
pub fn detect_serial_port(project: &Project) -> Option<String> {
    crate::ports::list_serial_ports(project).into_iter().next().map(|p| p.device)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_utf8_boundary() {
        let s = "abcd中".repeat(5000);
        let t = tail(&s, 8 * 1024);
        assert!(s.ends_with(t));
    }

    #[test]
    fn tail_short_untouched() {
        assert_eq!(tail("hello", 8192), "hello");
    }
}
