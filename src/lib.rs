//! ESP-IDF: an OpenIDEA plugin for SSH→WSL2 remote development.
//!
//! Everything that touches `idf.py` or the ESP-IDF toolchain runs on the
//! machine the project lives on (inside `openidea-server`), through the
//! wrapper in [`env`] (sources `export.sh`, then `exec idf.py`). The
//! dashboard is a web view speaking the v1 message envelope in [`views`].

mod clangd;
mod cmake;
mod data;
mod deps;
mod env;
mod exec;
mod gate;
mod newproject;
mod ports;
mod usb;

use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{
    Context, Error, Invocation, LogLevel, NotificationLevel, Plugin, Project, host, register_plugin,
};
use serde_json::{Value, json};

pub const DASHBOARD_VIEW: &str = "dashboard";
/// Plugin-owned storage key for the serial port picked in the dashboard
/// (the settings schema has `flashPort`, but the SDK offers no setter for it).
const PORT_STORAGE_KEY: &str = "flash_port";

#[derive(Default)]
pub struct EspIdf {
    /// Last detected ESP-IDF environment; `None` until first needed.
    idf_env: Option<env::IdfEnv>,
    /// Last detection failure, shown in the dashboard instead of a spinner.
    idf_env_error: Option<String>,
    /// Target chip from sdkconfig, refreshed on snapshot.
    target: Option<String>,
    /// Last detected serial port.
    port: Option<String>,
    /// USB serial devices found on the project machine; `None` = not scanned.
    ports: Option<Vec<ports::PortInfo>>,
    /// Cached clangd absolute path.
    clangd_path: Option<String>,
    /// Root path of the project this instance already verified as an ESP-IDF
    /// project — positive cache for the per-message guard in [`gate`].
    esp_root: Option<String>,
    /// Fingerprint of the settings the plugin reacts to. Used to notice
    /// changes made in Settings › Plugins › ESP-IDF now that the plugin no
    /// longer subscribes to the `settings-changed` event.
    settings_fingerprint: Option<String>,
}

impl EspIdf {
    fn project(ctx: &Invocation) -> Result<Project, Error> {
        ctx.project().ok_or_else(|| {
            Error::Failed("当前窗口没有打开的项目。请先打开一个 ESP-IDF 工程（远程窗口）。".into())
        })
    }

    /// Settings keys whose change invalidates cached detection state.
    const SETTING_KEYS: [&'static str; 5] =
        ["idfPath", "idfToolsPath", "flashPort", "flashBaud", "defaultTarget"];

    fn read_settings_fingerprint() -> String {
        Self::SETTING_KEYS
            .iter()
            .map(|k| host::setting_string(k).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\u{1f}")
    }

    /// Compensation for the removed `on-event:settings-changed`: when the user
    /// edits one of our settings in Settings › Plugins › ESP-IDF, drop the
    /// cached environment / port / clangd state the next time the plugin runs
    /// (snapshot, command or view message). Without this the stale `IDF_PATH`
    /// would linger until the user found the "重新检测环境" button.
    fn sync_settings(&mut self) {
        let fp = Self::read_settings_fingerprint();
        let changed = self.settings_fingerprint.as_deref().is_some_and(|prev| prev != fp);
        self.settings_fingerprint = Some(fp);
        if changed {
            self.invalidate_detection();
        }
    }

    /// Forgets everything derived from environment / settings detection.
    fn invalidate_detection(&mut self) {
        self.idf_env = None;
        self.idf_env_error = None;
        self.port = None;
        self.ports = None;
        self.clangd_path = None;
        env::invalidate_cache();
    }

    /// Layer-4 guard (see [`gate`]): confirms that the invoking window's
    /// project really is an ESP-IDF project before doing any work.
    ///
    /// `plugin.toml` `when` clauses already hide the UI outside ESP-IDF
    /// projects, but a keybinding (whose `when` cannot be set), another
    /// plugin calling our command, or a stale web view can still reach the
    /// handlers. Positive results are cached per project root so steady-state
    /// view messages cost nothing; a rejection clears the cache.
    fn ensure_esp_idf_project(&mut self, ctx: &Invocation) -> Result<(), Error> {
        if let Some(root) = self.esp_root.clone()
            && ctx.project().is_some_and(|p| p.root().ok().as_deref() == Some(root.as_str()))
        {
            return Ok(());
        }
        match gate::ensure_esp_idf_project(ctx) {
            Ok(()) => {
                self.esp_root = ctx.project().and_then(|p| p.root().ok());
                Ok(())
            }
            Err(e) => {
                self.esp_root = None;
                Err(e)
            }
        }
    }

    /// Detects (and caches) the ESP-IDF environment, or records the error.
    fn ensure_env(&mut self, ctx: &Invocation) -> Result<env::IdfEnv, Error> {
        // settings may have been edited since the last call (no event any more)
        self.sync_settings();
        if let Some(e) = &self.idf_env {
            return Ok(e.clone());
        }
        let project = Self::project(ctx)?;
        if let Err(e) = env::ensure_linux(&project) {
            let msg = e.to_string();
            self.idf_env_error = Some(msg.clone());
            return Err(Error::Failed(msg));
        }
        match env::detect(&project) {
            Ok(e) => {
                self.idf_env = Some(e.clone());
                self.idf_env_error = None;
                Ok(e)
            }
            Err(msg) => {
                self.idf_env_error = Some(msg.clone());
                Err(Error::Failed(msg))
            }
        }
    }

    /// Current target chip from sdkconfig (project may predate set-target).
    fn refresh_target(&mut self, project: &Project) {
        self.target = project
            .read_file("sdkconfig")
            .ok()
            .and_then(|text| {
                text.lines().find_map(|l| {
                    let l = l.trim();
                    l.strip_prefix("CONFIG_IDF_TARGET=\"")
                        .and_then(|r| r.strip_suffix('"'))
                        .map(str::to_string)
                })
            });
    }

    /// Updates the status bar entry for the invoking window only.
    ///
    /// The entry is declared in `plugin.toml` with a `when` clause (so it is
    /// hidden outside ESP-IDF projects). `host::set_status_item` would create a
    /// *global* item that ignores `when` and leak into every window once the
    /// plugin was activated anywhere, so the window-scoped setter is used.
    fn update_status_item(&self) {
        let text = match (&self.target, &self.idf_env) {
            (Some(t), Some(_)) => format!("ESP-IDF {t}"),
            (_, Some(_)) => "ESP-IDF".to_string(),
            (_, None) => "ESP-IDF ?".to_string(),
        };
        let _ = host::set_window_status_item(
            "target",
            &openidea_plugin::StatusItem {
                text,
                tooltip: Some("点击打开 ESP-IDF 仪表盘".into()),
                command: Some("open".into()),
            },
        );
    }

    fn baud(&self) -> String {
        host::setting_string("flashBaud").filter(|s| !s.is_empty()).unwrap_or_else(|| "921600".into())
    }

    fn default_target() -> String {
        host::setting_string("defaultTarget").filter(|s| !s.is_empty()).unwrap_or_else(|| "esp32".into())
    }

    /// The full snapshot pushed to the dashboard after `hello`/`refresh`/
    /// `resync` and after every state-changing operation.
    fn snapshot(&mut self, ctx: &Invocation) -> Value {
        // pick up Settings edits even without the `settings-changed` event
        self.sync_settings();
        let project = ctx.project();
        let env_state = match (&self.idf_env, &self.idf_env_error) {
            (Some(e), _) => json!({"ok": true, "idfPath": e.idf_path, "source": e.source}),
            (None, Some(err)) => json!({"ok": false, "error": err}),
            (None, None) => json!({"ok": null, "error": null}),
        };

        let mut deps_value = json!(null);
        let mut clangd_value = json!({"state": "unknown", "path": null, "snippet": null});
        let mut main_requires: Vec<String> = Vec::new();
        let mut main_cmake_exists = false;

        if let Some(project) = &project {
            self.refresh_target(project);
            if self.ports.is_none() {
                self.ports = Some(ports::list_serial_ports(project));
            }
            if self.port.is_none() {
                self.port = host::storage::get(PORT_STORAGE_KEY)
                    .ok()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .or_else(|| host::setting_string("flashPort").filter(|s| !s.is_empty()))
                    .or_else(|| {
                        self.ports.as_ref().and_then(|p| p.first().map(|x| x.device.clone()))
                    });
            }
            if let Ok(text) = project.read_file(cmake::CMAKE_FILE) {
                main_cmake_exists = true;
                main_requires = cmake::declared_requirements(&text);
            }
            deps_value = match deps::read_dependencies(project) {
                Ok(Some(list)) => json!({"exists": true, "entries": list}),
                Ok(None) => json!({"exists": false, "entries": []}),
                Err(_) => json!({"exists": false, "entries": [], "error": "读取失败（需 project.read 能力）"}),
            };
            if let Some(env) = &self.idf_env {
                if self.clangd_path.is_none() {
                    self.clangd_path = clangd::cached_path(project, env);
                }
            }
        }

        if let Some(path) = &self.clangd_path {
            clangd_value = json!({
                "state": "ok",
                "path": path,
                "snippet": clangd::clangd_snippet(path),
            });
        }

        let usb_state = match &project {
            Some(p) => usb::scan(p),
            None => usb::UsbState::default(),
        };

        self.update_status_item();

        json!({
            "v": 1,
            "op": "snapshot",
            "env": env_state,
            "target": self.target,
            "port": self.port,
            "ports": self.ports.clone().unwrap_or_default(),
            "usb": usb_state,
            "baud": self.baud(),
            "defaultTarget": Self::default_target(),
            "deps": deps_value,
            "clangd": clangd_value,
            "mainCmakeExists": main_cmake_exists,
            "mainRequires": main_requires,
            "commands": data::commands(),
            "peripherals": data::peripherals(),
        })
    }

    fn push(&self, view: &str, value: &Value) {
        let _ = host::post_view_message(view, &value.to_string());
    }

    /// `push(self.snapshot(ctx))` — split so the mutable borrow of
    /// `snapshot` ends before `push` borrows `self` again.
    fn push_snapshot(&mut self, view: &str, ctx: &Invocation) {
        let snap = self.snapshot(ctx);
        self.push(view, &snap);
    }

    fn notice(view: Option<&str>, level: NotificationLevel, text: &str) {
        if let Some(view) = view {
            let _ = host::post_view_message(
                view,
                &json!({"v": 1, "op": "notice", "level": if matches!(level, NotificationLevel::Error) { "error" } else if matches!(level, NotificationLevel::Warning) { "warning" } else { "info" }, "text": text}).to_string(),
            );
        }
        let _ = host::notify(level, "ESP-IDF", text);
    }

    /// idf.py args for the one-click palette commands.
    fn quick_idf_args(&self, id: &str) -> Vec<String> {
        match id {
            "build" => vec!["build".into()],
            "flash" => match &self.port {
                Some(p) => vec!["-p".into(), p.clone(), "-b".into(), self.baud(), "flash".into()],
                None => vec!["flash".into()],
            },
            "monitor" => match &self.port {
                Some(p) => vec!["-p".into(), p.clone(), "monitor".into()],
                None => vec!["monitor".into()],
            },
            "menuconfig" => vec!["menuconfig".into()],
            "reconfigure" => vec!["reconfigure".into()],
            _ => vec![id.to_string()],
        }
    }

    /// Central idf.py dispatcher shared by palette commands and the
    /// dashboard's command-reference tab.
    fn execute_idf(
        &mut self,
        ctx: &Invocation,
        command_id: &str,
        args: &[String],
        view: Option<&str>,
    ) -> Result<(), Error> {
        // Belt and braces: every idf.py invocation funnels through here.
        // (`new-project` creation uses `newproject::create` directly, which is
        // the one flow that must work outside an existing ESP-IDF project.)
        self.ensure_esp_idf_project(ctx)?;
        let idf_env = self.ensure_env(ctx)?;
        let project = Self::project(ctx)?;

        // Every flash first runs the `espfix` permission fix (chmod 666 on
        // /dev/ttyUSB* and /dev/ttyACM*). If sudo wants a password, stop and
        // open a terminal running `espfix` so the user can type it.
        let is_flash = command_id == "flash" || args.iter().any(|a| a == "flash");
        if is_flash
            && let usb::FlashPrep::NeedsPassword(blocked) = usb::prepare_flash(
                &project,
                args.iter().position(|a| a == "-p").and_then(|i| args.get(i + 1)).map(String::as_str),
            )
        {
            let terminal_opened = usb::open_fix_terminal(&project).is_ok();
            self.push_snapshot(DASHBOARD_VIEW, ctx);
            let how = if terminal_opened {
                "已打开终端，请在其中输入 sudo 密码完成授权，然后重新点击烧录。"
            } else {
                "请在 WSL2 终端手动运行 espfix（或 sudo chmod 666 /dev/ttyUSB* /dev/ttyACM*）后重新烧录。"
            };
            return Err(Error::Failed(format!(
                "烧录前自动执行 espfix 需要 sudo 密码：{} 当前不可写。\n{how}\n\
                 想免密烧录可执行：sudo usermod -aG dialout $USER（重开终端生效），\
                 或为 chmod 配置 sudo NOPASSWD。",
                blocked.join("、")
            )));
        }

        if data::is_terminal_command(command_id) {
            let title = format!("ESP-IDF: {}", args.join(" "));
            let key = format!("esp-idf-{command_id}");
            exec::open_idf_terminal(&project, &idf_env, &key, &title, args)?;
            return Ok(());
        }

        let mut ev = exec::ExecEvents::new(view, format!("idf.py {}", args.join(" ")));
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
        let out = exec::run_idf(&project, &idf_env, args, &mut events)?;
        if out.success() {
            if command_id == "set-target" {
                self.target = None; // re-read from the regenerated sdkconfig
            }
            let snapshot = self.snapshot(ctx);
            self.push(DASHBOARD_VIEW, &snapshot);
            if view.is_none() {
                let _ = host::output_reveal(exec::OUTPUT_CHANNEL);
                Self::notice(None, NotificationLevel::Info, &format!("idf.py {} 完成。", args.join(" ")));
            }
            Ok(())
        } else {
            let _ = host::output_reveal(exec::OUTPUT_CHANNEL);
            Err(Error::Failed(out.error_text()))
        }
    }

    // ------------------------------------------------------------------
    // dashboard / dialog message handling
    // ------------------------------------------------------------------

    fn on_page_message(&mut self, view: &str, text: &str, ctx: &Invocation) -> Result<(), Error> {
        let msg: Value = serde_json::from_str(text).map_err(|e| Error::Invalid(format!("消息不是合法 JSON：{e}")))?;
        let v = msg.get("v").and_then(Value::as_i64).unwrap_or(1);
        if v != 1 {
            Self::notice(Some(view), NotificationLevel::Warning, &format!("不支持的消息版本 v={v}"));
            return Ok(());
        }
        let op = msg.get("op").and_then(Value::as_str).unwrap_or_default();

        let raw_view = view;
        // dialogs report a result; everything else belongs to the dashboard
        let view = if matches!(view, "new-project" | "add-dependency") { DASHBOARD_VIEW } else { view };

        // Layer-4 guard: the dashboard and the add-dependency dialog are
        // project-scoped. The new-project dialog is the bootstrap path — it
        // must work from an empty folder or any other project type.
        let bootstrap = raw_view == "new-project" && op == "new-project";
        if !bootstrap
            && let Err(e) = self.ensure_esp_idf_project(ctx)
        {
            Self::notice(Some(view), NotificationLevel::Warning, &format!("ESP-IDF 仪表盘不可用：{e}"));
            return Ok(());
        }

        match op {
            "hello" => {
                self.push_snapshot(view, ctx);
                Ok(())
            }
            "resync" => {
                // Compensation for the removed `files-changed` event: re-read
                // sdkconfig / idf_component.yml / main/CMakeLists.txt and
                // rescan serial ports, keeping the detected IDF environment.
                self.sync_settings();
                self.ports = None;
                self.push_snapshot(view, ctx);
                Ok(())
            }
            "refresh" => {
                self.invalidate_detection();
                self.push_snapshot(view, ctx);
                Ok(())
            }
            "list-ports" => self.op_list_ports(view, ctx),
            "select-port" => self.op_select_port(view, &msg, ctx),
            "fix-usb" => self.op_fix_usb(view, ctx),
            "add-component" => self.op_add_component(view, &msg, ctx),
            "exec" => self.op_exec(view, &msg, ctx),
            "new-project" => self.op_new_project(view, &msg, ctx),
            "add-dep" => self.op_add_dep(view, &msg, ctx),
            "remove-dep" => self.op_remove_dep(view, &msg, ctx),
            "install-clangd" => self.op_install_clangd(view, ctx),
            "copy" => {
                let text = msg.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                match host::copy_to_clipboard(&text) {
                    Ok(()) => Self::notice(Some(view), NotificationLevel::Info, "已复制到剪贴板。"),
                    Err(Error::Denied(_)) => Self::notice(
                        Some(view),
                        NotificationLevel::Warning,
                        "复制失败：clipboard 能力未授权。可在 设置 › 插件 › ESP-IDF 中开启。",
                    ),
                    Err(e) => Self::notice(Some(view), NotificationLevel::Error, &format!("复制失败：{e}")),
                }
                Ok(())
            }
            other => {
                Self::notice(Some(view), NotificationLevel::Warning, &format!("未知操作：{other}"));
                Ok(())
            }
        }
    }

    /// Re-scans `/dev/ttyUSB*` / `/dev/ttyACM*` on the project machine.
    fn op_list_ports(&mut self, view: &str, ctx: &Invocation) -> Result<(), Error> {
        let project = Self::project(ctx)?;
        let found = ports::list_serial_ports(&project);
        if found.is_empty() {
            Self::notice(
                Some(view),
                NotificationLevel::Warning,
                "没有发现 USB 串口（/dev/ttyUSB*、/dev/ttyACM*）。\n\
                 WSL2 里需要先在 Windows 侧挂载 USB 设备：usbipd list → usbipd attach --wsl --busid <总线ID>；\n\
                 并确认当前用户在 dialout 组（sudo usermod -aG dialout $USER 后重开终端）。",
            );
        }
        self.ports = Some(found);
        self.push_snapshot(view, ctx);
        Ok(())
    }

    /// One-click "fix USB flashing environment": appends the `espfix` alias to
    /// `~/.bashrc` and runs the same `chmod 666` now. Falls back to opening a
    /// terminal when sudo needs a password.
    fn op_fix_usb(&mut self, view: &str, ctx: &Invocation) -> Result<(), Error> {
        let project = Self::project(ctx)?;
        let alias_msg = match usb::ensure_alias(&project) {
            Ok(true) => "已把 alias espfix 写入 ~/.bashrc".to_string(),
            Ok(false) => "alias espfix 已在 ~/.bashrc 中".to_string(),
            Err(e) => format!("写入 alias espfix 失败：{e}"),
        };
        let outcome = match usb::apply_now(&project) {
            Ok(o) => o,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("{alias_msg}；但执行 espfix 失败：{e}"));
                self.push_snapshot(view, ctx);
                return Ok(());
            }
        };
        // re-enumerate so the port dropdown reflects the current devices
        self.ports = Some(ports::list_serial_ports(&project));
        match outcome {
            usb::ApplyOutcome::NoDevices => Self::notice(
                Some(view),
                NotificationLevel::Warning,
                &format!(
                    "已执行 espfix，但 WSL2 里还没有 USB 串口（/dev/ttyUSB*、/dev/ttyACM*）。\n\
                     请先在 Windows 侧执行 usbipd attach --wsl --busid <总线ID>，再回来点「刷新串口」。\n\
                     {alias_msg}，每次烧录前会自动执行。"
                ),
            ),
            usb::ApplyOutcome::AlreadyWritable => Self::notice(
                Some(view),
                NotificationLevel::Info,
                &format!("USB 串口权限正常，无需修复（已执行 espfix 检查）。\n{alias_msg}，每次烧录前会自动执行。"),
            ),
            usb::ApplyOutcome::Fixed => Self::notice(
                Some(view),
                NotificationLevel::Info,
                &format!(
                    "已修复 USB 串口权限：sudo chmod 666 /dev/ttyUSB* /dev/ttyACM*。\n\
                     {alias_msg}，每次烧录前会自动执行。"
                ),
            ),
            usb::ApplyOutcome::NeedsPassword => match usb::open_fix_terminal(&project) {
                Ok(()) => Self::notice(
                    Some(view),
                    NotificationLevel::Warning,
                    &format!(
                        "执行 espfix 需要 sudo 密码：已打开终端，请在其中输入密码完成 chmod 666。\n\
                         完成后回到仪表盘点「刷新串口」；{alias_msg}，以后也可在终端直接运行 espfix。"
                    ),
                ),
                Err(e) => Self::notice(
                    Some(view),
                    NotificationLevel::Error,
                    &format!(
                        "执行 espfix 需要 sudo 密码，但打开终端失败：{e}\n\
                         请在 WSL2 终端手动运行 espfix（或 sudo chmod 666 /dev/ttyUSB* /dev/ttyACM*）。\n\
                         {alias_msg}。"
                    ),
                ),
            },
        }
        self.push_snapshot(view, ctx);
        Ok(())
    }

    /// Persists the serial port chosen in the dashboard header.
    fn op_select_port(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let port = msg.get("port").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        if !port.is_empty() && !valid_device_path(&port) {
            Self::notice(Some(view), NotificationLevel::Error, &format!("串口设备路径不合法：{port}"));
            return Ok(());
        }
        if port.is_empty() {
            let _ = host::storage::delete(PORT_STORAGE_KEY);
            self.port = None;
        } else {
            let _ = host::storage::set(PORT_STORAGE_KEY, &port);
            self.port = Some(port);
        }
        self.push_snapshot(view, ctx);
        Ok(())
    }

    /// One-click "use this peripheral": adds its driver component(s) to
    /// `main/CMakeLists.txt`.
    fn op_add_component(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let components: Vec<String> = msg
            .get("components")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if components.is_empty() {
            return Ok(());
        }
        if let Some(bad) = components.iter().find(|c| !valid_component_name(c)) {
            Self::notice(Some(view), NotificationLevel::Error, &format!("组件名不合法：{bad}"));
            return Ok(());
        }
        let project = Self::project(ctx)?;
        let Ok(text) = project.read_file(cmake::CMAKE_FILE) else {
            Self::notice(
                Some(view),
                NotificationLevel::Error,
                "未找到 main/CMakeLists.txt（当前项目是 ESP-IDF 工程吗？）。",
            );
            return Ok(());
        };
        let update = match cmake::add_requirements(&text, &components) {
            Ok(u) => u,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("无法更新 main/CMakeLists.txt：{e}"));
                return Ok(());
            }
        };
        if update.added.is_empty() {
            Self::notice(
                Some(view),
                NotificationLevel::Info,
                &format!("{} 已在 main/CMakeLists.txt 的依赖中，无需修改。", update.already.join("、")),
            );
            self.push_snapshot(view, ctx);
            return Ok(());
        }
        match project.write_file(cmake::CMAKE_FILE, &update.content) {
            Ok(()) => {
                let mut text = format!(
                    "已把 {} 加入 main/CMakeLists.txt 的 REQUIRES/PRIV_REQUIRES，下次 build 会自动重新配置。",
                    update.added.join("、")
                );
                if !update.already.is_empty() {
                    text.push_str(&format!("\n已在依赖中：{}", update.already.join("、")));
                }
                Self::notice(Some(view), NotificationLevel::Info, &text);
                self.push_snapshot(view, ctx);
            }
            Err(Error::Denied(_)) => Self::notice(
                Some(view),
                NotificationLevel::Error,
                "写入 main/CMakeLists.txt 需要 project.write 能力：请在 设置 › 插件 › ESP-IDF 中授权后重试。",
            ),
            Err(e) => Self::notice(
                Some(view),
                NotificationLevel::Error,
                &format!("写入 main/CMakeLists.txt 失败：{e}"),
            ),
        }
        Ok(())
    }

    fn op_exec(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let command_id =
            msg.get("commandId").and_then(Value::as_str).ok_or_else(|| Error::Invalid("缺少 commandId".into()))?;
        let args: Vec<String> = msg
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();

        if command_id == "create-project" {
            // the wizard dialog carries the semantics; the card routes there
            host::reveal_view("new-project")?;
            return Ok(());
        }

        let args = if args.is_empty() { self.quick_idf_args(command_id) } else { args };
        let res = self.execute_idf(ctx, command_id, &args, Some(view));
        if let Err(e) = res {
            Self::notice(Some(view), NotificationLevel::Error, &format!("执行失败：\n{e}"));
        }
        Ok(())
    }

    fn op_new_project(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let get = |k: &str| msg.get(k).and_then(Value::as_str).map(str::to_string).unwrap_or_default();
        let name = get("name");
        let path = get("path");
        let cpp = msg.get("cpp").and_then(Value::as_bool).unwrap_or(false);
        let target = msg.get("target").and_then(Value::as_str).map(str::to_string);
        let open = msg.get("open").and_then(Value::as_bool).unwrap_or(true);

        if path.is_empty() {
            Self::notice(Some(view), NotificationLevel::Error, "目标目录不能为空（WSL2 内绝对路径）。");
            return Ok(());
        }
        let idf_env = match self.ensure_env(ctx) {
            Ok(e) => e,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("{e}"));
                return Ok(());
            }
        };
        let project = Self::project(ctx)?;
        let mut ev = exec::ExecEvents::new(Some(view), format!("idf.py create-project {name}"));
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
        match newproject::create(&project, &idf_env, &name, &path, cpp, target.as_deref(), open, &mut events) {
            Ok(dir) => {
                Self::notice(
                    Some(view),
                    NotificationLevel::Info,
                    &format!("工程已创建：{dir}\n新工程已按所选芯片执行 set-target。"),
                );
                self.push_snapshot(view, ctx);
            }
            Err(e) => Self::notice(Some(view), NotificationLevel::Error, &format!("{e}")),
        }
        Ok(())
    }

    fn op_add_dep(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let spec = msg.get("spec").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let component = msg.get("component").and_then(Value::as_str).map(str::to_string);
        if !valid_dependency_spec(&spec) {
            Self::notice(
                Some(view),
                NotificationLevel::Error,
                &format!("依赖格式应为 命名空间/组件名[=版本]，如 espressif/mdns=^1.2。收到：{spec}"),
            );
            return Ok(());
        }
        let idf_env = match self.ensure_env(ctx) {
            Ok(e) => e,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("{e}"));
                return Ok(());
            }
        };
        let project = Self::project(ctx)?;
        let mut ev = exec::ExecEvents::new(Some(view), format!("idf.py add-dependency {spec}"));
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
        match deps::add_dependency(&project, &idf_env, &spec, component.as_deref(), &mut events) {
            Ok(_) => {
                Self::notice(Some(view), NotificationLevel::Info, &format!("已添加 {spec} 并执行 reconfigure 同步依赖树。"));
                self.push_snapshot(view, ctx);
            }
            Err(e) => Self::notice(Some(view), NotificationLevel::Error, &format!("添加依赖失败：\n{e}")),
        }
        Ok(())
    }

    fn op_remove_dep(&mut self, view: &str, msg: &Value, ctx: &Invocation) -> Result<(), Error> {
        let dep = msg.get("dep").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let purge = msg.get("purgeManaged").and_then(Value::as_bool).unwrap_or(false);
        if dep.is_empty() {
            return Ok(());
        }
        let idf_env = match self.ensure_env(ctx) {
            Ok(e) => e,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("{e}"));
                return Ok(());
            }
        };
        let project = Self::project(ctx)?;
        let mut ev = exec::ExecEvents::new(Some(view), format!("remove dependency {dep}"));
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
        match deps::remove_dependency(&project, &idf_env, &dep, purge, &mut events) {
            Ok(()) => self.push_snapshot(view, ctx),
            Err(e) => Self::notice(Some(view), NotificationLevel::Error, &format!("移除依赖失败：\n{e}")),
        }
        Ok(())
    }

    fn op_install_clangd(&mut self, view: &str, ctx: &Invocation) -> Result<(), Error> {
        let idf_env = match self.ensure_env(ctx) {
            Ok(e) => e,
            Err(e) => {
                Self::notice(Some(view), NotificationLevel::Error, &format!("{e}"));
                return Ok(());
            }
        };
        let project = Self::project(ctx)?;
        let mut ev = exec::ExecEvents::new(Some(view), "idf_tools.py install esp-clang");
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
        match clangd::locate_or_install(&project, &idf_env, &mut events) {
            Ok(path) => {
                self.clangd_path = Some(path.clone());
                let snippet = clangd::clangd_snippet(&path);
                Self::notice(
                    Some(view),
                    NotificationLevel::Info,
                    &format!(
                        "esp-clang 已就绪：{path}\n配置片段已复制（若已授权剪贴板）。\
                         请将其粘贴到语言服务器(clangd)设置；建议保留 --query-driver=**。"
                    ),
                );
                if host::copy_to_clipboard(&snippet).is_ok() {
                    // copied silently; the snippet is also shown in the dashboard
                }
                self.push_snapshot(view, ctx);
            }
            Err(e) => Self::notice(Some(view), NotificationLevel::Error, &format!("{e}")),
        }
        Ok(())
    }
}

/// `/dev/ttyUSB0`, `/dev/ttyACM1`, `/dev/serial/by-id/...` — a POSIX device
/// path without spaces or shell metacharacters.
fn valid_device_path(p: &str) -> bool {
    p.starts_with("/dev/")
        && p.len() <= 96
        && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
}

/// IDF component names are lowercase identifiers like `esp_driver_i2c`.
fn valid_component_name(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= 48
        && c.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn valid_dependency_spec(spec: &str) -> bool {
    let base = spec.split('=').next().unwrap_or(spec);
    match base.split_once('/') {
        Some((ns, name)) => {
            !ns.is_empty()
                && !name.is_empty()
                && ns.len() + name.len() <= 128
                && ns.bytes().chain(name.bytes())
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        }
        None => false,
    }
}

impl Plugin for EspIdf {
    /// Layer 3: activation deliberately registers nothing global.
    ///
    /// - Every command, the dashboard view and the status bar item are gated
    ///   by a `when` clause in `plugin.toml`, so the IDE never shows them in
    ///   non-ESP-IDF projects and never calls into this code from there.
    /// - `activation` lists only user-triggered events (no global
    ///   `on-event:*`), so the wasm module is not loaded just because a
    ///   workspace is open.
    /// - `Context` carries only plugin metadata and the granted capabilities —
    ///   it has no project handle, so the project type *cannot* be inspected
    ///   here. That check lives at the first per-window entry: every command
    ///   handler and every dashboard message goes through
    ///   [`EspIdf::ensure_esp_idf_project`] (layer 4) before touching state.
    ///
    /// Consequently there is no `host::subscribe`, no `host::set_status_item`,
    /// and no state initialisation in this function.
    fn activate(&mut self, ctx: &Context) -> Result<(), Error> {
        host::log(
            LogLevel::Debug,
            &format!("esp-idf: activate (api {}, caps: {})", ctx.api_version, ctx.capabilities.join(",")),
        );
        Ok(())
    }

    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        // pick up Settings edits even without the `settings-changed` event
        self.sync_settings();

        // Layer-4 guard. `when` already hides these commands outside ESP-IDF
        // projects, but a keybinding (Ctrl+Alt+E cannot carry a `when`), another
        // plugin calling us, or a stale UI can still reach this handler.
        // `new-project` is exempt on purpose: creating a project is how one
        // *becomes* an ESP-IDF project, so it must work from anywhere.
        if id != "new-project"
            && let Err(e) = self.ensure_esp_idf_project(ctx)
        {
            // Friendly message instead of an error dialog; the guard logged a warn.
            return Ok(Some(format!("已跳过 ESP-IDF 命令 {id}：{e}")));
        }

        match id {
            "open" => {
                host::reveal_view(DASHBOARD_VIEW)?;
                Ok(None)
            }
            "new-project" => {
                host::reveal_view("new-project")?;
                Ok(None)
            }
            "add-dependency" => {
                host::reveal_view("add-dependency")?;
                Ok(None)
            }
            "reload-env" => {
                self.invalidate_detection();
                match self.ensure_env(ctx) {
                    Ok(e) => {
                        Self::notice(None, NotificationLevel::Info, &format!("ESP-IDF 环境已重新定位：{}", e.idf_path));
                        Ok(None)
                    }
                    Err(e) => {
                        Self::notice(None, NotificationLevel::Error, &format!("{e}"));
                        Ok(None)
                    }
                }
            }
            "fix-usb" => {
                let _ = host::reveal_view(DASHBOARD_VIEW);
                self.op_fix_usb(DASHBOARD_VIEW, ctx)?;
                Ok(None)
            }
            "set-target" => {
                let items: Vec<_> = newproject::TARGETS
                    .iter()
                    .map(|(k, label)| openidea_plugin::PickItem::new(k, &format!("{k} — {label}")))
                    .collect();
                let Some(target) = host::pick("选择目标芯片（将清除 build 并重新生成 sdkconfig）", &items)? else {
                    return Ok(None);
                };
                self.execute_idf(ctx, "set-target", &["set-target".into(), target.clone()], None)?;
                Self::notice(None, NotificationLevel::Info, &format!("目标已设置为 {target}。"));
                Ok(None)
            }
            "build" | "flash" | "monitor" | "menuconfig" | "reconfigure" => {
                let args = self.quick_idf_args(id);
                self.execute_idf(ctx, id, &args, None)?;
                Ok(None)
            }
            "install-clangd" => {
                let idf_env = self.ensure_env(ctx)?;
                let project = Self::project(ctx)?;
                let mut ev = exec::ExecEvents::new(None, "idf_tools.py install esp-clang");
        let mut events: Option<&mut exec::ExecEvents> = Some(&mut ev);
                let path = clangd::locate_or_install(&project, &idf_env, &mut events)?;
                self.clangd_path = Some(path.clone());
                let snippet = clangd::clangd_snippet(&path);
                Self::notice(
                    None,
                    NotificationLevel::Info,
                    &format!(
                        "esp-clang 路径：{path}\n请把下面的配置粘贴到语言服务器(clangd)设置：\n{snippet}\n\
                         （建议保留 --query-driver=**，并先成功 build 一次以生成 compile_commands.json）"
                    ),
                );
                Ok(Some(snippet))
            }
            other => Err(format!("unknown command {other}").into()),
        }
    }

    // No `handle_events`: the plugin no longer subscribes to workbench events.
    // External file edits are picked up by the dashboard's `resync` operation
    // (refresh button / window focus), and Settings edits by `sync_settings`.
}

impl Views for EspIdf {
    /// Declared views are web pages (`web = …`); `render` is only a fallback
    /// for the improbable case the web body cannot load.
    fn render(&mut self, _view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        Ok(View::message("ESP-IDF 仪表盘加载中…（若长时间空白请检查 web/ 目录）"))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if let ViewEvent::Message(text) = event {
            let text = text.clone();
            return self.on_page_message(view, &text, ctx);
        }
        if event.closed() {
            // dialog dismissed: nothing to clean up (state lives in the plugin)
        }
        Ok(())
    }
}

register_plugin!(EspIdf, views);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    /// Mock host whose project looks like an ESP-IDF project (sdkconfig present).
    fn esp_host() -> MockHost {
        let host = MockHost::install();
        host.add_file("sdkconfig", "CONFIG_IDF_TARGET=\"esp32\"\n");
        host
    }

    /// Mock host whose project looks like a plain CMake project (STM32-like).
    fn stm32_host() -> MockHost {
        let host = MockHost::install();
        host.add_file(
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.22)\nproject(stm32f4)\nadd_executable(fw Core/Src/main.c)\n",
        );
        host.add_file("main/CMakeLists.txt", "add_library(app STATIC app.c)\n");
        host
    }

    #[test]
    fn validates_dependency_specs() {
        assert!(valid_dependency_spec("espressif/mdns"));
        assert!(valid_dependency_spec("espressif/mdns=^1.2"));
        assert!(valid_dependency_spec("espressif/mdns=*"));
        assert!(!valid_dependency_spec("mdns"));
        assert!(!valid_dependency_spec("espressif/mdns; rm -rf /"));
        assert!(!valid_dependency_spec(""));
    }

    #[test]
    fn validates_component_and_device_names() {
        assert!(valid_component_name("esp_driver_i2c"));
        assert!(valid_component_name("sdmmc"));
        assert!(!valid_component_name(""));
        assert!(!valid_component_name("Esp; rm -rf /"));
        assert!(!valid_component_name("esp driver"));
        assert!(!valid_component_name("1abc"));
        assert!(valid_device_path("/dev/ttyUSB0"));
        assert!(valid_device_path("/dev/serial/by-id/usb-X_Y-if00"));
        assert!(!valid_device_path("ttyUSB0"));
        assert!(!valid_device_path("/dev/tty USB0"));
        assert!(!valid_device_path("/dev/ttyUSB0; reboot"));
    }

    #[test]
    fn hello_returns_snapshot() {
        let host = esp_host();
        let mut plugin = EspIdf::default();
        plugin
            .on_page_message("dashboard", r#"{"v":1,"op":"hello"}"#, &host.invocation())
            .unwrap();
        let sent = host.view_messages();
        let last = sent.last().expect("a snapshot was pushed");
        let v: Value = serde_json::from_str(&last.1).unwrap();
        assert_eq!(last.0, "dashboard");
        assert_eq!(v["op"], "snapshot");
        assert_eq!(v["v"], 1);
        assert_eq!(v["commands"].as_array().unwrap().len(), 14);
        assert_eq!(v["peripherals"].as_array().unwrap().len(), 18);
        // port selection & CMake requirements travel with every snapshot
        assert!(v["ports"].is_array());
        assert!(v["mainRequires"].is_array());
        // USB permission state for the header chip / one-click fix
        assert!(v["usb"].is_object());
        assert!(v["usb"]["aliasPresent"].is_boolean());
        assert!(v["usb"]["devices"].is_array());
    }

    #[test]
    fn unknown_op_is_a_notice_not_an_error() {
        let host = esp_host();
        let mut plugin = EspIdf::default();
        plugin
            .on_page_message("dashboard", r#"{"v":1,"op":"nope"}"#, &host.invocation())
            .unwrap();
        let sent = host.view_messages();
        assert!(sent.iter().any(|(_, m)| m.contains("未知操作")));
    }

    #[test]
    fn bad_json_reports_error() {
        let host = MockHost::install();
        let mut plugin = EspIdf::default();
        assert!(plugin.on_page_message("dashboard", "not json", &host.invocation()).is_err());
    }

    // ---------------- project-type gate (layers 3 & 4) ----------------

    #[test]
    fn dashboard_is_refused_in_non_esp_project_with_a_logged_warning() {
        let host = stm32_host();
        let mut plugin = EspIdf::default();
        plugin
            .on_page_message("dashboard", r#"{"v":1,"op":"hello"}"#, &host.invocation())
            .unwrap();
        // no snapshot was pushed — only a warning notice
        let sent = host.view_messages();
        assert!(
            !sent.iter().any(|(_, m)| m.contains("\"op\":\"snapshot\"")),
            "non-ESP-IDF project must not receive a snapshot: {sent:?}"
        );
        assert!(sent.iter().any(|(_, m)| m.contains("ESP-IDF 仪表盘不可用")));
        assert!(host.logs().iter().any(|(lvl, msg)| *lvl == LogLevel::Warn && msg.contains("guard")));
    }

    #[test]
    fn commands_are_skipped_in_non_esp_project() {
        let host = stm32_host();
        let mut plugin = EspIdf::default();
        let out = plugin.run_command("build", &host.invocation(), None).unwrap();
        let msg = out.expect("a friendly message instead of an error");
        assert!(msg.contains("已跳过 ESP-IDF 命令 build"), "{msg}");
        // nothing was executed or revealed
        assert!(host.revealed_views().is_empty());
        assert!(host.logs().iter().any(|(lvl, _)| *lvl == LogLevel::Warn));
    }

    #[test]
    fn open_works_in_esp_project() {
        let host = esp_host();
        let mut plugin = EspIdf::default();
        plugin.run_command("open", &host.invocation(), None).unwrap();
        assert_eq!(host.revealed_views(), vec![DASHBOARD_VIEW.to_string()]);
        assert!(host.logs().iter().any(|(lvl, _)| *lvl == LogLevel::Debug));
    }

    #[test]
    fn new_project_is_the_bootstrap_exception() {
        // works even in a non-ESP project (and an empty folder): it is how a
        // project becomes an ESP-IDF project
        let host = stm32_host();
        let mut plugin = EspIdf::default();
        assert!(plugin.run_command("new-project", &host.invocation(), None).unwrap().is_none());
        assert_eq!(host.revealed_views(), vec!["new-project".to_string()]);
    }

    #[test]
    fn settings_change_invalidates_cached_detection() {
        let host = esp_host();
        let mut plugin = EspIdf::default();
        plugin.sync_settings(); // baseline fingerprint
        plugin.idf_env = Some(env::IdfEnv {
            idf_path: "/old/esp/esp-idf".into(),
            idf_tools_path: None,
            source: "settings".into(),
        });
        host.set_setting("idfPath", "\"/new/esp/esp-idf\"");
        plugin.sync_settings();
        assert!(plugin.idf_env.is_none(), "editing IDF_PATH must drop the cached environment");
        // unchanged settings keep the cache
        plugin.idf_env = Some(env::IdfEnv {
            idf_path: "/new/esp/esp-idf".into(),
            idf_tools_path: None,
            source: "settings".into(),
        });
        plugin.sync_settings();
        assert!(plugin.idf_env.is_some());
    }

    #[test]
    fn resync_reads_project_files_without_dropping_env() {
        let host = esp_host();
        let mut plugin = EspIdf::default();
        plugin.idf_env = Some(env::IdfEnv {
            idf_path: "/esp/esp-idf".into(),
            idf_tools_path: None,
            source: "settings".into(),
        });
        host.add_file("main/idf_component.yml", "dependencies:\n  idf: '>=5.0'\n");
        plugin
            .on_page_message("dashboard", r#"{"v":1,"op":"resync"}"#, &host.invocation())
            .unwrap();
        assert!(plugin.idf_env.is_some(), "resync keeps the detected environment");
        let sent = host.view_messages();
        let last = sent.last().unwrap();
        let v: Value = serde_json::from_str(&last.1).unwrap();
        assert_eq!(v["op"], "snapshot");
    }
}
