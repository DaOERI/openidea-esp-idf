//! ESP-IDF environment detection and the bash wrapper every idf.py call goes
//! through. The plugin runs on the machine the project lives on (inside
//! `openidea-server`), so "remote execution" here means: resolve the ESP-IDF
//! installation on that machine, then wrap every command in a script that
//! sources `export.sh` before exec'ing idf.py.
//!
//! Why the wrapper exists:
//! - the SSH exec channel (and thus the server process) starts with a minimal
//!   environment; `idf.py` is usually not on PATH;
//! - plugin processes may only *add* environment variables, never replace
//!   inherited ones — so `IDF_PATH` itself cannot be set through the
//!   `Command` env and is exported from plugin-unique names instead.

use openidea_plugin::{Error, Project, host};
use serde::{Deserialize, Serialize};

pub const ENV_STORAGE_KEY: &str = "idf_env";

/// A resolved ESP-IDF installation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdfEnv {
    /// Absolute path to the ESP-IDF checkout (contains export.sh).
    pub idf_path: String,
    /// Optional IDF_TOOLS_PATH override (defaults to ~/.espressif).
    pub idf_tools_path: Option<String>,
    /// Where the value came from: "settings" | "cache" | "environment" | "scan".
    pub source: String,
}

/// Single-quote a value for safe interpolation into a bash script.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Runs a short bash probe in the project root and returns its trimmed stdout.
/// Fails on a non-zero exit status, including the stderr text.
pub fn probe(project: &Project, script: &str) -> Result<String, Error> {
    let args = vec!["-c".to_string(), script.to_string()];
    let out = project.run_process("bash", &args, None)?;
    let text = out.stdout.trim().to_string();
    let status = out.status.unwrap_or(-1);
    if status != 0 {
        let stderr = out.stderr.trim();
        let mut msg = format!("bash 退出码 {status}（在项目所在机器上执行）");
        if !stderr.is_empty() {
            msg.push('\n');
            msg.push_str(stderr);
        }
        return Err(Error::Failed(msg));
    }
    Ok(text)
}

/// Normalizes a path copied from Windows into a POSIX path usable inside
/// WSL2: strips `\\wsl.localhost\<distro>` / `\\wsl$\<distro>` prefixes,
/// converts backslashes, collapses duplicate slashes and prepends `/` to
/// paths that obviously start at the filesystem root (`home\...`, `mnt\...`).
/// Relative paths (e.g. `esp\esp-idf`) are returned as `esp/esp-idf` and
/// resolved against `$HOME` later.
pub fn normalize_user_path(raw: &str) -> String {
    let mut s = raw.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    let lower = s.to_ascii_lowercase();
    for prefix in ["\\\\wsl.localhost\\", "\\\\wsl$\\", "//wsl.localhost/", "//wsl$/"] {
        if lower.starts_with(prefix) {
            let rest = &s[prefix.len()..];
            s = rest
                .find(['\\', '/'])
                .map(|i| rest[i + 1..].to_string())
                .unwrap_or_default();
            break;
        }
    }
    let mut out = s.replace('\\', "/");
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if !out.is_empty() && !out.starts_with('/') {
        let first = out.split('/').next().unwrap_or("");
        if matches!(first, "home" | "root" | "mnt" | "opt" | "usr" | "var" | "srv" | "tmp" | "etc") {
            out.insert(0, '/');
        }
    }
    out
}

/// Validates a user-supplied path on the project machine and returns the
/// absolute POSIX path when `<path>/export.sh` exists. Relative paths are
/// resolved against `$HOME`.
fn resolve_idf_path(project: &Project, path: &str) -> Option<String> {
    let clean = normalize_user_path(path);
    if clean.is_empty() {
        return None;
    }
    let script = format!(
        "p={p}\ncase \"$p\" in /*) ;; *) p=\"$HOME/$p\" ;; esac\n\
         if [ -f \"$p/export.sh\" ]; then printf '%s' \"$p\"; else exit 1; fi",
        p = sh_quote(&clean)
    );
    probe(project, &script).ok().filter(|s| !s.is_empty())
}

/// Same normalization as [`resolve_idf_path`] but for a tools directory that
/// does not need to exist yet.
fn resolve_tools_path(project: &Project, raw: &str) -> Option<String> {
    let clean = normalize_user_path(raw);
    if clean.is_empty() {
        return None;
    }
    let script = format!(
        "p={p}\ncase \"$p\" in /*) ;; *) p=\"$HOME/$p\" ;; esac\nprintf '%s' \"$p\"",
        p = sh_quote(&clean)
    );
    probe(project, &script).ok().filter(|s| !s.is_empty())
}

/// Reads `~/.espressif/idf-env.json` (written by the ESP-IDF installer) and
/// returns the first installed IDF whose `export.sh` still exists.
fn scan_idf_env_json(project: &Project) -> Option<String> {
    let script = r#"python3 - <<'PY' 2>/dev/null
import json, os, sys
try:
    data = json.load(open(os.path.expanduser("~/.espressif/idf-env.json")))
except Exception:
    sys.exit(1)
for item in data.get("idfInstalled", {}).values():
    p = item.get("path", "")
    if p and os.path.isfile(os.path.join(p, "export.sh")):
        print(p)
        sys.exit(0)
sys.exit(1)
PY"#;
    probe(project, script).ok().filter(|s| !s.is_empty())
}

/// Last-resort scan of common install directories (covers nested layouts such
/// as `~/esp/esp-idf-v5.4.1/esp-idf-v5.4.1`).
fn scan_well_known(project: &Project) -> Option<String> {
    let script = r#"for d in "$HOME/esp/esp-idf" "$HOME/esp-idf" \
    "$HOME"/esp/*/* "$HOME"/esp/* "$HOME"/esp-idf/* "$HOME"/esp-idf* \
    /opt/esp-idf /opt/esp/esp-idf; do
    if [ -f "$d/export.sh" ]; then printf %s "$d"; exit 0; fi
done
exit 1"#;
    probe(project, script).ok().filter(|s| !s.is_empty())
}

/// The plugin only makes sense on the remote (Linux/WSL2) machine: it is the
/// machine the *project* lives on. Detect obvious misuse early.
pub fn ensure_linux(project: &Project) -> Result<String, Error> {
    match probe(project, "uname -s") {
        Ok(os) if os == "Linux" => Ok(os),
        Ok(os) => Err(Error::Failed(format!(
            "此插件面向远程（SSH/WSL2）Linux 项目使用；当前项目运行在 {os} 上。\n\
             请通过 文件 › 远程开发 打开位于 WSL2 中的项目后再使用。"
        ))),
        Err(e) => Err(Error::Failed(format!(
            "无法在项目所在机器上执行命令。可能原因：process:bash 能力未授权，或项目未受信任。\n{e}"
        ))),
    }
}

/// Five-level fallback chain: settings → storage cache → inherited
/// environment → `idf-env.json` → well-known paths. The result is cached in
/// `host::storage`.
pub fn detect(project: &Project) -> Result<IdfEnv, String> {
    // 1) explicit setting wins (after Windows-path normalization), but is
    //    still validated on the remote machine
    if let Some(p) = host::setting_string("idfPath").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        let tools = host::setting_string("idfToolsPath")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|t| resolve_tools_path(project, &t));
        if let Some(resolved) = resolve_idf_path(project, &p) {
            let env = IdfEnv { idf_path: resolved, idf_tools_path: tools, source: "settings".into() };
            return finish(env);
        }
        // A wrong setting must not hide a working install: suggest what the
        // machine actually has.
        let wanted = normalize_user_path(&p);
        let looks_windows = p.contains('\\')
            || p.to_ascii_lowercase().contains("wsl.localhost")
            || p.to_ascii_lowercase().contains("wsl$");
        let hint = if looks_windows {
            format!(
                "\n你填的是 Windows/UNC 风格路径；IDF_PATH 必须是 WSL2 内的 Linux 绝对路径（正斜杠）。\
                 \n已自动转换为 {wanted} 检查，仍找不到 export.sh。"
            )
        } else {
            format!("\n已检查：{wanted}/export.sh（不存在）")
        };
        let extra = match scan_idf_env_json(project).or_else(|| scan_well_known(project)) {
            Some(ok) => format!(
                "\n已自动发现可用的 ESP-IDF：{ok}\n请把设置中的 IDF_PATH 改为该路径，或清空改用自动探测。"
            ),
            None => String::new(),
        };
        return Err(format!(
            "设置中的 IDF_PATH 无效：{p}{hint}{extra}\n请在 设置 › 插件 › ESP-IDF 中修正该路径。"
        ));
    }

    // 2) cached from a previous session
    if let Ok(Some(raw)) = host::storage::get(ENV_STORAGE_KEY)
        && let Ok(env) = serde_json::from_str::<IdfEnv>(&raw)
        && resolve_idf_path(project, &env.idf_path).is_some()
    {
        let env = IdfEnv { source: "cache".into(), ..env };
        return finish(env);
    }

    // 3) IDF_PATH inherited from the login-shell environment read by the server
    if let Ok(found) = probe(project, r#"test -n "${IDF_PATH:-}" && printf %s "$IDF_PATH""#)
        && let Some(resolved) = resolve_idf_path(project, &found)
    {
        return finish(IdfEnv { idf_path: resolved, idf_tools_path: None, source: "environment".into() });
    }

    // 4) installer's idf-env.json, then well-known directories
    if let Some(found) = scan_idf_env_json(project).or_else(|| scan_well_known(project)) {
        return finish(IdfEnv { idf_path: found, idf_tools_path: None, source: "scan".into() });
    }

    Err(
        "未找到 ESP-IDF 环境。请任选其一：\n\
         1. 在 设置 › 插件 › ESP-IDF 的 IDF_PATH 中填写 WSL2 内的 Linux 绝对路径（含 export.sh），\
         例如 /home/dev/esp/esp-idf；\n\
         2. 或确认该机器已安装 ESP-IDF（bash -c '. ~/esp/esp-idf/export.sh' 可用）。"
            .into(),
    )
}

fn finish(env: IdfEnv) -> Result<IdfEnv, String> {
    if let Ok(json) = serde_json::to_string(&env)
        && host::storage::set(ENV_STORAGE_KEY, &json).is_err()
    {
        // Caching is best-effort; detection itself succeeded.
    }
    Ok(env)
}

/// Drop the cached environment (used by the reload-env command and when the
/// settings change).
pub fn invalidate_cache() {
    let _ = host::storage::delete(ENV_STORAGE_KEY);
}

const COMMON_PREFIX: &str = r#"set -eu
: "${ESP_IDF_PLUGIN_IDF_PATH:?esp-idf plugin: IDF_PATH not passed}"
export IDF_PATH="$ESP_IDF_PLUGIN_IDF_PATH"
if [ ! -f "$IDF_PATH/export.sh" ]; then echo "export.sh not found under $IDF_PATH" >&2; exit 127; fi
if [ -n "${ESP_IDF_PLUGIN_TOOLS_PATH:-}" ]; then export IDF_TOOLS_PATH="$ESP_IDF_PLUGIN_TOOLS_PATH"; fi
_envlog="$(mktemp)"
if ! . "$IDF_PATH/export.sh" >/dev/null 2>"$_envlog"; then
  echo "[esp-idf] sourcing $IDF_PATH/export.sh failed:" >&2
  cat "$_envlog" >&2
  rm -f "$_envlog"
  exit 126
fi
rm -f "$_envlog""#;

/// Wrapper for `idf.py …`. Exit codes: 126 = sourcing export.sh failed,
/// 127 = export.sh missing or idf.py not found on PATH afterwards.
pub fn idf_command(env: &IdfEnv, idf_args: &[String]) -> host::Command {
    let script = format!("{COMMON_PREFIX}\nexec idf.py \"$@\"");
    let mut c = host::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .arg("idf.py") // bash -c: $0
        .args(idf_args.iter().map(String::as_str));
    c = c.env("ESP_IDF_PLUGIN_IDF_PATH", &env.idf_path);
    if let Some(t) = &env.idf_tools_path {
        c = c.env("ESP_IDF_PLUGIN_TOOLS_PATH", t);
    }
    c
}

/// Wrapper for `python $IDF_PATH/tools/idf_tools.py …` (esp-clang install).
pub fn idf_tools_command(env: &IdfEnv, tool_args: &[String]) -> host::Command {
    let script = format!(
        "{COMMON_PREFIX}\nexec python \"$IDF_PATH/tools/idf_tools.py\" \"$@\""
    );
    let mut c = host::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .arg("idf_tools.py") // bash -c: $0
        .args(tool_args.iter().map(String::as_str));
    c = c.env("ESP_IDF_PLUGIN_IDF_PATH", &env.idf_path);
    if let Some(t) = &env.idf_tools_path {
        c = c.env("ESP_IDF_PLUGIN_TOOLS_PATH", t);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_shell_values() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn normalizes_windows_style_paths() {
        // UNC path copied from Windows Explorer
        assert_eq!(
            normalize_user_path(r"\\wsl.localhost\ubuntu2404_esp\home\dev\esp\esp-idf-v5.4.1\esp-idf-v5.4.1"),
            "/home/dev/esp/esp-idf-v5.4.1/esp-idf-v5.4.1"
        );
        // older \\wsl$\ form, backslashes, duplicate separators
        assert_eq!(
            normalize_user_path(r"\\wsl$\Ubuntu\home\u\esp\\esp-idf"),
            "/home/u/esp/esp-idf"
        );
        // path missing its leading slash but starting at a root dir
        assert_eq!(
            normalize_user_path(r"home\dev\esp\esp-idf-v5.4.1\esp-idf-v5.4.1"),
            "/home/dev/esp/esp-idf-v5.4.1/esp-idf-v5.4.1"
        );
        // relative path is left relative (resolved against $HOME later)
        assert_eq!(
            normalize_user_path(r"esp\esp-idf-v5.4.1\esp-idf-v5.4.1"),
            "esp/esp-idf-v5.4.1/esp-idf-v5.4.1"
        );
        // already-correct POSIX path with quotes / spaces / trailing slash
        assert_eq!(normalize_user_path(" \"/home/dev/esp/esp-idf/\" "), "/home/dev/esp/esp-idf");
        assert_eq!(normalize_user_path("'/mnt/d/esp idf'"), "/mnt/d/esp idf");
    }

    #[test]
    fn wrapper_sources_and_execs() {
        let env = IdfEnv {
            idf_path: "/home/me/esp/esp-idf".into(),
            idf_tools_path: Some("/home/me/.espressif".into()),
            source: "settings".into(),
        };
        let cmd = idf_command(&env, &["build".into()]);
        assert_eq!(cmd.program, "bash");
        assert_eq!(&cmd.args[0], "-c");
        let script = &cmd.args[1];
        assert!(script.contains(". \"$IDF_PATH/export.sh\""));
        assert!(script.contains("exec idf.py \"$@\""));
        assert_eq!(&cmd.args[2], "idf.py");
        assert_eq!(&cmd.args[3], "build");
        assert!(cmd.env.iter().any(|(k, v)| k == "ESP_IDF_PLUGIN_IDF_PATH" && v == "/home/me/esp/esp-idf"));
        assert!(cmd.env.iter().any(|(k, _)| k == "ESP_IDF_PLUGIN_TOOLS_PATH"));
    }
}
