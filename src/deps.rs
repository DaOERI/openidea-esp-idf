//! Component dependency management against `main/idf_component.yml`.
//!
//! Adding goes through `idf.py add-dependency` (the component manager edits
//! the manifest itself). ESP-IDF has no `remove-dependency` command, so
//! removal is: line-level edit of the manifest (comments preserved) → drop
//! `dependencies.lock` → `idf.py reconfigure`, with automatic rollback of the
//! manifest when reconfigure fails. `managed_components` is only deleted
//! after an explicit user confirmation (the directory may hold manual edits).

use crate::env::{self, IdfEnv};
use crate::exec::{self, ExecEvents, ExecOutcome};
use openidea_plugin::{Error, Project, host};

pub const MANIFEST: &str = "main/idf_component.yml";

/// One `dependencies:` entry as shown in the dashboard table.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DependencyEntry {
    /// e.g. `espressif/mdns`
    pub name: String,
    /// version constraint or nested summary, e.g. `^1.2` / `{version: 1.2}`
    pub spec: String,
}

fn indent_of(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    Some(line.len() - trimmed.len())
}

/// Parses the `dependencies:` mapping of a component manifest. Purely
/// line-based: unknown structure is ignored rather than fatal.
pub fn parse_dependencies(yml: &str) -> Vec<DependencyEntry> {
    let lines: Vec<&str> = yml.lines().collect();
    let mut out = Vec::new();
    let Some(dep_start) = lines.iter().position(|l| l.trim_end() == "dependencies:") else {
        return out;
    };
    let Some(entry_indent) = (dep_start + 1..lines.len())
        .map(|i| indent_of(lines[i]).map(|ind| (i, ind)))
        .find_map(|x| x)
        .map(|(_, ind)| ind)
    else {
        return out;
    };
    let mut i = dep_start + 1;
    while i < lines.len() {
        let Some(ind) = indent_of(lines[i]) else {
            i += 1;
            continue;
        };
        if ind < entry_indent {
            break; // next top-level key
        }
        if ind == entry_indent {
            let entry = lines[i].trim();
            if let Some((name, value)) = entry.split_once(':') {
                let name = name.trim().trim_matches('"').trim_matches('\'').to_string();
                let value = value.trim();
                let spec = if value.is_empty() {
                    // nested mapping: look ahead for a version:/path: line
                    let nested: Vec<&str> = lines[i + 1..]
                        .iter()
                        .take_while(|l| indent_of(l).is_none_or(|n| n > ind))
                        .filter(|l| indent_of(l).is_some())
                        .copied()
                        .collect();
                    nested
                        .iter()
                        .find(|l| l.trim().starts_with("version:"))
                        .map(|l| l.trim().trim_start_matches("version:").trim().to_string())
                        .unwrap_or_else(|| "(nested)".into())
                } else {
                    value.to_string()
                };
                out.push(DependencyEntry { name, spec });
            }
        }
        i += 1;
    }
    out
}

/// Removes one entry (its own line plus deeper-indented continuation lines)
/// from `dependencies:`, leaving the rest of the file byte-identical.
/// Returns the new file text, or None when the entry is not listed.
pub fn remove_dependency_entry(yml: &str, dep: &str) -> Option<String> {
    let lines: Vec<&str> = yml.lines().collect();
    let Some(dep_start) = lines.iter().position(|l| l.trim_end() == "dependencies:") else {
        return None;
    };
    let Some((_, entry_indent)) = (dep_start + 1..lines.len())
        .map(|i| indent_of(lines[i]).map(|ind| (i, ind)))
        .find_map(|x| x)
    else {
        return None;
    };
    let mut i = dep_start + 1;
    let mut cut_from: Option<usize> = None;
    while i < lines.len() {
        let Some(ind) = indent_of(lines[i]) else {
            i += 1;
            continue;
        };
        if ind < entry_indent {
            break;
        }
        if ind == entry_indent {
            let entry = lines[i].trim();
            if let Some((name, _)) = entry.split_once(':') {
                let name = name.trim().trim_matches('"').trim_matches('\'');
                if name == dep {
                    cut_from = Some(i);
                    break;
                }
            }
        }
        i += 1;
    }
    let cut_from = cut_from?;
    // extend over nested continuation lines only (deeper indent);
    // comments and blank lines between entries are preserved
    let mut cut_to = cut_from + 1;
    while cut_to < lines.len() {
        match indent_of(lines[cut_to]) {
            Some(ind) if ind > entry_indent => cut_to += 1,
            _ => break,
        }
    }
    let kept: Vec<&str> =
        lines[..cut_from].iter().chain(lines[cut_to..].iter()).copied().collect();
    let mut text = kept.join("\n");
    if yml.ends_with('\n') && !text.ends_with('\n') {
        text.push('\n');
    }
    Some(text)
}

/// Validates a dependency name for safe use in shell commands.
pub fn valid_dep_name(dep: &str) -> bool {
    !dep.is_empty()
        && dep.len() <= 128
        && dep
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

/// Reads the current dependency list; `Ok(None)` when the manifest does not
/// exist yet (empty state in the dashboard).
pub fn read_dependencies(project: &Project) -> Result<Option<Vec<DependencyEntry>>, Error> {
    match project.read_file(MANIFEST) {
        Ok(yml) => Ok(Some(parse_dependencies(&yml))),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn add_dependency(
    project: &Project,
    env: &IdfEnv,
    spec: &str,
    component: Option<&str>,
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<ExecOutcome, Error> {
    let mut idf_args = vec!["add-dependency".to_string(), spec.to_string()];
    if let Some(c) = component.filter(|c| !c.is_empty()) {
        idf_args.push(format!("--component={c}"));
    }
    let out = exec::run_idf(project, env, &idf_args, events)?;
    if !out.success() {
        return Err(Error::Failed(out.error_text()));
    }
    // let the component manager recompute the tree right away
    let mut quiet = ExecEvents::new(None, "idf.py reconfigure");
    let mut quiet_opt: Option<&mut ExecEvents> = Some(&mut quiet);
    let _ = exec::run_idf(project, env, &["reconfigure".into()], &mut quiet_opt)?;
    Ok(out)
}

/// The removal flow. `purge_managed` additionally deletes
/// `managed_components/<dep>` — the caller must have confirmed this.
pub fn remove_dependency(
    project: &Project,
    env: &IdfEnv,
    dep: &str,
    purge_managed: bool,
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<(), Error> {
    if !valid_dep_name(dep) {
        return Err(Error::Invalid(format!("非法的依赖名：{dep}")));
    }
    if let Some(ev) = events.as_mut() {
        ev.push_notice(&format!("正在从 {MANIFEST} 移除 {dep} 并执行 reconfigure …"));
    }
    if project.read_file(MANIFEST).is_err_and(|e| matches!(e, Error::NotFound(_))) {
        return Err(Error::NotFound(format!("未找到 {MANIFEST}")));
    }
    let original = project.read_file(MANIFEST)?;
    let edited = remove_dependency_entry(&original, dep)
        .ok_or_else(|| Error::Invalid(format!("{dep} 不在 {MANIFEST} 的 dependencies 中")))?;

    project
        .write_file(MANIFEST, &edited)
        .map_err(|e| Error::Failed(format!("写入 {MANIFEST} 失败（需要 project.write 能力）：{e}")))?;

    // lock files are regenerated by reconfigure; both historic locations
    let _ = env::probe(project, "rm -f main/dependencies.lock dependencies.lock");

    let mut reconf_ev = ExecEvents::new(None, "idf.py reconfigure");
    let mut reconf_opt: Option<&mut ExecEvents> = Some(&mut reconf_ev);
    let reconf = exec::run_idf(project, env, &["reconfigure".into()], &mut reconf_opt)?;
    if !reconf.success() {
        // roll back so the manifest is never left broken
        let _ = project.write_file(MANIFEST, &original);
        return Err(Error::Failed(format!(
            "reconfigure 失败（已回滚 {MANIFEST}）：\n{}",
            reconf.error_text()
        )));
    }

    if purge_managed {
        let script = format!("rm -rf managed_components/{}", env::sh_quote(dep));
        env::probe(project, &script)?;
    }

    host::notify(
        openidea_plugin::NotificationLevel::Info,
        "已移除依赖",
        &format!("已从 {MANIFEST} 移除 {dep}，并执行 reconfigure 同步依赖树。"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"## component manifest
version: "1.0"
description: demo
dependencies:
    espressif/mdns: "^1.2"
    ## a commented dependency
    espressif/esp_lcd_touch_ft5x06: "*"
    mycompany/driver:
        version: ">=2.0"
        rules:
            - if: "target in [esp32s3]"
    idf: ">=5.1"
"#;

    #[test]
    fn parses_entries() {
        let deps = parse_dependencies(SAMPLE);
        assert_eq!(deps.len(), 4);
        assert_eq!(deps[0].name, "espressif/mdns");
        assert_eq!(deps[0].spec, "\"^1.2\"");
        assert_eq!(deps[2].name, "mycompany/driver");
        assert_eq!(deps[2].spec, "\">=2.0\"");
        assert_eq!(deps[3].spec, "\">=5.1\"");
    }

    #[test]
    fn removes_single_line_entry_keeping_comments() {
        let edited = remove_dependency_entry(SAMPLE, "espressif/mdns").unwrap();
        assert!(!edited.contains("espressif/mdns"));
        assert!(edited.contains("## a commented dependency"));
        assert!(edited.contains("mycompany/driver"));
        assert!(edited.starts_with("## component manifest"));
    }

    #[test]
    fn removes_nested_entry_with_children() {
        let edited = remove_dependency_entry(SAMPLE, "mycompany/driver").unwrap();
        assert!(!edited.contains("mycompany/driver"));
        assert!(!edited.contains("rules:"));
        assert!(!edited.contains("if: \"target in [esp32s3]\""));
        assert!(edited.contains("espressif/mdns"));
        assert!(edited.contains("idf:"));
    }

    #[test]
    fn removing_missing_entry_is_none() {
        assert!(remove_dependency_entry(SAMPLE, "nope/nope").is_none());
        assert!(remove_dependency_entry("version: 1\n", "x/y").is_none());
    }

    #[test]
    fn validates_dep_names() {
        assert!(valid_dep_name("espressif/mdns"));
        assert!(valid_dep_name("a-b_c.d/e"));
        assert!(!valid_dep_name("espressif/mdns; rm -rf /"));
        assert!(!valid_dep_name(""));
        assert!(!valid_dep_name("x y"));
    }
}
