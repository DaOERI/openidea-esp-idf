//! esp-clang installation and clangd path discovery (module 4 of DESIGN.md).
//!
//! Paths differ across ESP-IDF versions (`tools/esp-clang/…/esp-clang/bin/clangd`,
//! newer `tools/clangd/…`, `tools/esp-clangd/…`), so nothing is hardcoded:
//! after (optionally) installing via `idf_tools.py install`, the binary is
//! located by scanning `$IDF_TOOLS_PATH/tools` on the project machine. The
//! absolute path is then turned into a ready-to-paste clangd configuration
//! snippet.

use crate::env::{self, IdfEnv};
use crate::exec::{self, ExecEvents};
use openidea_plugin::{Error, Project, host};

pub const CLANGD_STORAGE_KEY: &str = "clangd_path";

/// First clangd binary found under the tool directory, `None` when absent.
fn scan_for_clangd(project: &Project, env: &IdfEnv) -> Option<String> {
    let tools_root = env.idf_tools_path.clone().unwrap_or_else(|| "$HOME/.espressif".into());
    let script = format!(
        "find {0}/tools -maxdepth 7 -type f -name clangd -executable -print 2>/dev/null | head -n 1",
        env::sh_quote(&tools_root)
    );
    env::probe(project, &script).ok().filter(|p| !p.is_empty())
}

/// The ready-to-paste configuration snippet (deliverable 6 of DESIGN.md).
pub fn clangd_snippet(path: &str) -> String {
    format!(
        "{{\n  \"clangd.path\": \"{path}\",\n  \"clangd.arguments\": [\n    \"--query-driver=**\",\n    \"--compile-commands-dir=build\",\n    \"--background-index\"\n  ]\n}}"
    )
}

/// Full locate-or-install flow. Returns the absolute clangd path on success.
///
/// Installing downloads from the network and can take minutes, so it runs
/// through the streaming primitive with a cancellable task.
pub fn locate_or_install(
    project: &Project,
    env: &IdfEnv,
    events: &mut Option<&mut ExecEvents<'_>>,
) -> Result<String, Error> {
    // 1) already installed?
    if let Some(path) = scan_for_clangd(project, env) {
        return finish(path);
    }
    // 2) install via idf_tools.py; the tool id differs across IDF versions
    let mut last_error = String::new();
    for tool in ["esp-clang", "clangd", "esp-clangd"] {
        if let Some(ev) = events.as_mut() {
            ev.push_notice(&format!("esp-clang 未检测到，正在安装：idf_tools.py install {tool} …"));
        }
        let cmd = env::idf_tools_command(env, &["install".into(), tool.into()]);
        let title = format!("idf_tools.py install {tool}");
        let out = exec::run_stream_command(project, &cmd, &title, events)?;
        if out.success() {
            // 3) locate again
            if let Some(path) = scan_for_clangd(project, env) {
                if let Some(ev) = events.as_mut() {
                    ev.push_notice("esp-clang 安装完成。");
                }
                return finish(path);
            }
        } else {
            last_error = out.error_text();
        }
    }
    Err(Error::Failed(format!(
        "未能定位或安装 esp-clang。可能原因与下一步建议：\n\
         · 网络：WSL2 无法访问下载源（{last_error}）— 检查代理或使用镜像；\n\
         · 权限：{} 不可写；\n\
         · 版本：该 ESP-IDF 版本（< v5.1）不含 esp-clang 工具 — 升级 IDF，或手动安装 LLVM clangd 后在设置中填写其路径。",
        env.idf_tools_path.as_deref().unwrap_or("~/.espressif")
    )))
}

fn finish(path: String) -> Result<String, Error> {
    let _ = host::storage::set(CLANGD_STORAGE_KEY, &path);
    Ok(path)
}

/// Reads the cached path (validated to still exist) without any install.
pub fn cached_path(project: &Project, env: &IdfEnv) -> Option<String> {
    if let Ok(Some(raw)) = host::storage::get(CLANGD_STORAGE_KEY)
        && let script = format!("test -x {0} && printf %s {0}", env::sh_quote(&raw))
        && let Ok(found) = env::probe(project, &script)
        && !found.is_empty()
    {
        return Some(raw);
    }
    scan_for_clangd(project, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_format() {
        let s = clangd_snippet("/home/u/.espressif/tools/esp-clang/esp-18.1.2/esp-clang/bin/clangd");
        assert!(s.contains("\"clangd.path\": \"/home/u/.espressif/tools/esp-clang/esp-18.1.2/esp-clang/bin/clangd\""));
        assert!(s.contains("--query-driver=**"));
        assert!(s.contains("--compile-commands-dir=build"));
    }
}
