//! New blank project creation via `idf.py create-project` (module 2 of
//! DESIGN.md), plus the target-chip follow-up and opening the result.

use crate::env::{self, IdfEnv};
use crate::exec::{self, ExecEvents};
use openidea_plugin::{Error, Project, host};

/// Must be a valid project name for idf.py *and* shell-safe for the probes.
pub fn valid_project_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    name.len() <= 64 && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Sanitizes a user-provided parent path into a form safe to embed in the
/// existence probe; absolute WSL2 paths expected (`~` allowed).
fn join_dir(path: &str, name: &str) -> String {
    let p = path.trim_end_matches('/');
    format!("{p}/{name}")
}

/// Creates the project. `target`, when given, additionally runs
/// `set-target` (new projects have no chip set and will not build).
pub fn create(
    project: &Project,
    env: &IdfEnv,
    name: &str,
    path: &str,
    cpp: bool,
    target: Option<&str>,
    open_after: bool,
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<String, Error> {
    if !valid_project_name(name) {
        return Err(Error::Invalid(
            "工程名必须以字母或下划线开头，仅含字母/数字/下划线/连字符，最长 64 字符。".into(),
        ));
    }
    if path.trim().is_empty() {
        return Err(Error::Invalid("目标目录不能为空（WSL2 内绝对路径，如 ~/esp/projects）。".into()));
    }

    // existence pre-check on the remote machine; idf.py refuses non-empty dirs
    let target_dir = join_dir(path, name);
    let exists =
        env::probe(project, &format!("test -e {}", env::sh_quote(&target_dir))).is_ok();
    if exists {
        return Err(Error::Invalid(format!(
            "目录已存在：{target_dir}\nidf.py 会拒绝在非空目录创建工程，请更换工程名或目标路径。"
        )));
    }

    let mut idf_args = vec!["create-project".into(), name.into(), "--path".into(), path.into()];
    if cpp {
        idf_args.push("--cpp".into());
    }
    let out = exec::run_idf(project, env, &idf_args, events)?;
    if !out.success() {
        return Err(Error::Failed(out.error_text()));
    }

    // a fresh project has no target: set it right away when requested
    if let Some(target) = target.filter(|t| !t.is_empty()) {
        if let Some(ev) = events.as_mut() {
            ev.push_notice(&format!("工程已创建，正在设置目标芯片 {target} …"));
        }
        let st = exec::run_idf(project, env, &["set-target".into(), target.into()], events)?;
        if !st.success() {
            host::notify(
                openidea_plugin::NotificationLevel::Warning,
                "目标芯片设置失败",
                &format!("工程已创建于 {target_dir}，但 set-target {target} 失败，可在仪表盘中重试。\n{}", st.error_text()),
            );
        }
    }

    if open_after {
        // always runs on the desktop: opening a WSL2 path opens a remote window
        if let Err(e) = host::open_project(&target_dir, false) {
            host::notify(
                openidea_plugin::NotificationLevel::Warning,
                "无法自动打开工程",
                &format!("工程位于 {target_dir}，请手动通过 文件 › 远程开发 打开。\n{e}"),
            );
        }
    }
    Ok(target_dir)
}

/// The target chips offered by `set-target`.
pub const TARGETS: &[(&str, &str)] = &[
    ("esp32", "ESP32 经典款"),
    ("esp32s2", "ESP32-S2"),
    ("esp32s3", "ESP32-S3"),
    ("esp32c3", "ESP32-C3 RISC-V"),
    ("esp32c6", "ESP32-C6 RISC-V"),
    ("esp32h2", "ESP32-H2 RISC-V"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        assert!(valid_project_name("hello_world"));
        assert!(valid_project_name("my-app_2"));
        assert!(!valid_project_name("2fast"));
        assert!(!valid_project_name(""));
        assert!(!valid_project_name("has space"));
        assert!(!valid_project_name("a;rm"));
        assert!(!valid_project_name("中文"));
    }

    #[test]
    fn joins_paths() {
        assert_eq!(join_dir("~/esp/projects/", "demo"), "~/esp/projects/demo");
        assert_eq!(join_dir("/opt/x", "demo"), "/opt/x/demo");
    }
}
