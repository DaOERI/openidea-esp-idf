# OpenIDEA ESP-IDF 可视化插件 — 实现方案

> 状态：**v0.1 设计稿** · 目标 API：`openidea:plugin@^1.21`（OpenIDEA 0.1.58+）
> 场景：桌面端（Windows）通过 **SSH 连接 WSL2**，ESP-IDF 运行在 WSL2 中。
> 本文按提示词的 6 项交付物组织：§1 清单与入口、§2 远程执行原语、§3 功能模块、§4 外设速查数据、§5 错误与边界清单、§6 clangd 配置格式；§7 UI 与交互、§8 路线图为补充。
>
> ⚠️ 代码约定：文中 Rust 片段按 OpenIDEA Rust SDK（`sdk/rust/openidea-plugin`）的**语义**编写，宿主函数签名（`Project::run_process`、`host::start_run` 等）以仓库 `wit/` 与 SDK 实际定义为准，落地时按签名微调。所有远程命令一律经 §2 的原语执行。

---

## 0. 架构总览与关键决策

### 0.1 OpenIDEA 远程架构回顾

```
桌面端 (Windows)                         WSL2 (远程机器)
┌──────────────┐   SSH exec channel   ┌─────────────────────────────┐
│  UI / webview │ ──remote_invoke──▶ │ openidea-server (ide-host)   │
│  命令路由      │   JSON-RPC 2.0     │  ├─ 项目、文件、索引、终端      │
│  插件视图      │ ◀────event/notification────┤                   │
└──────────────┘                     │  ├─ ★ 插件 WASM 在此运行      │
                                     │  │   (随窗口连接同步到服务端)   │
                                     │  └─ process:bash              │
                                     │        └─ source export.sh    │
                                     │            └─ idf.py ...      │
                                     └─────────────────────────────┘
```

关键事实（来自 OpenIDEA 文档，决定本插件形态）：

1. **插件代码在项目所在的机器上运行**。远程窗口中，桌面端把已启用的代码插件同步给 `openidea-server`，由它在 WSL2 侧运行——文件读取、进程、网络、诊断都作用于 WSL2，`process:` 程序也在那里解析。**因此本插件不需要自己建 SSH 通道**；要封装的是「ESP-IDF 环境加载 + 进程调用」这一个原语。
2. **SSH exec channel 只有最小环境变量**。服务端启动时会读取登录 shell 的环境，但 ESP-IDF 的 `export.sh` 通常不会出现在登录 shell 里 → `idf.py` 大概率不在 PATH 中，必须显式加载。
3. **插件对进程只能「新增」环境变量，不能替换/删除已有变量** → 不能靠 env 参数传 `PATH`/`IDF_PATH` 覆盖，必须用 `bash -c "… source export.sh …"` 包装脚本。
4. **进程在受信任项目的项目根目录中运行** → 项目未受信任时 `process:` 能力不可用，需要引导用户信任。
5. **项目插件（`.openidea/plugins/`）目前不能在远程项目中运行** → 本插件必须**全局安装**（设置 › 插件 从磁盘安装 / `openidea-plugin link`）。
6. **WASM 调用预算**：命令/事件 5 秒；开启任务（`tasks.begin`）60 秒，每次 `report`/`is_cancelled` 重置；更长的工作必须走 run / 终端接口（由 IDE 托管，完成时经 `run-exited`/`terminal-exited` 事件回告插件）。
7. `process:bash` 授权会把 `bash` 解析为绝对路径并记录内容哈希，每次启动前复检——远程项目由 WSL2 侧服务器检查。升级 bash 后需用户「批准新文件」。

### 0.2 关键决策

| # | 决策 | 理由 |
|---|------|------|
| ① | 唯一执行原语 `run_idf(args, mode)`，全部功能经它出 | 满足"所有 ESP-IDF 操作经内部远程原语"的约束；环境问题集中一处解决 |
| ② | 原语 = `process:bash` + 生成式包装脚本（source export.sh → exec idf.py） | 规避"只能新增环境变量"与最小登录环境两个限制 |
| ③ | 执行分三通道：`Sync`（run_process + task）/ `Run`（IDE run，供 build/flash）/ `Terminal`（供 monitor/menuconfig） | 对齐 WASM 调用时长预算；长命令不受 60s 限制；TUI 需要 PTY |
| ④ | IDF 环境探测四级回退：设置 → storage 缓存 → 登录 shell `$IDF_PATH` → 常见路径扫描 | 路径不硬编码；跨 IDF 版本可移植 |
| ⑤ | 插件全局安装，dashboard 为 webview（`location = "bottom"`）+ 两个对话框 | 远程窗口中视图/通知/状态栏照常显示；webview 仅负责展示，逻辑全在 WASM |
| ⑥ | 命令文档与外设速查数据以 `include_str!` JSON 内嵌进 WASM，经 postMessage 快照推给页面 | 数据随插件走、无需网络；webview 沙箱无网络能力 |
| ⑦ | 删除依赖 = 行级编辑 `idf_component.yml`（保留注释）+ 删 `dependencies.lock` + `idf.py reconfigure`；`managed_components` 仅在用户确认后删除 | 忠实还原 ESP-IDF 实际机制（无 remove-dependency 命令） |
| ⑧ | 环境探测结果缓存在 `host::storage`，settings-changed / 探测失败时失效 | 空闲 5 分钟回收、服务器空闲退出后无需重复探测 |

---

## 1. 交付物 1：插件清单与入口定义

### 1.1 `plugin.toml`

```toml
id = "espressif.esp-idf"        # 发布时改为你的发布者命名空间前缀
name = "ESP-IDF"
version = "0.1.0"
description = "ESP-IDF visual assistant for SSH/WSL2 remote development: idf.py command reference, new project wizard, component dependency manager, esp-clang installer and peripheral cheat sheets."
categories = ["tools", "frameworks"]
icon = "icon.svg"
engines.openidea = "^1.21"
wasm = "dist/plugin.wasm"
activation = [
  "on-command:*",
  "on-view:dashboard",
  "on-event:files-changed",     # ^1.3；刷新 idf_component.yml 依赖列表
  "on-event:run-exited",        # ^1.4；build/flash 等完成回告
  "on-event:terminal-exited",   # ^1.4；monitor/menuconfig 会话结束
]

[capabilities]
required = ["process:bash", "storage"]
optional  = ["clipboard", "events", "ide.commands", "run.output"]

[capabilities.reasons]
"process:bash" = "Run idf.py / idf_tools.py inside WSL2 through a shell wrapper that sources the ESP-IDF environment."
"storage"     = "Cache the detected IDF_PATH and IDF_TOOLS_PATH between sessions."
"clipboard"   = "Copy peripheral headers/skeletons and the clangd path to the clipboard."
"events"      = "Refresh the dependency list when idf_component.yml changes on disk."
"ide.commands" = "Open a newly created project in the IDE after idf.py create-project."
"run.output"  = "Stream build/flash output into the ESP-IDF output channel."

[[contributes.commands]]
id = "open"
title = "ESP-IDF: Open Dashboard"
category = "ESP-IDF"

[[contributes.commands]]
id = "new-project"
title = "ESP-IDF: New Project…"
category = "ESP-IDF"

[[contributes.commands]]
id = "set-target"
title = "ESP-IDF: Set Target Chip…"
category = "ESP-IDF"

[[contributes.commands]]
id = "build"
title = "ESP-IDF: Build"
category = "ESP-IDF"

[[contributes.commands]]
id = "flash"
title = "ESP-IDF: Flash"
category = "ESP-IDF"

[[contributes.commands]]
id = "monitor"
title = "ESP-IDF: Open Serial Monitor"
category = "ESP-IDF"

[[contributes.commands]]
id = "menuconfig"
title = "ESP-IDF: Menuconfig"
category = "ESP-IDF"

[[contributes.commands]]
id = "reconfigure"
title = "ESP-IDF: Reconfigure"
category = "ESP-IDF"

[[contributes.commands]]
id = "add-dependency"
title = "ESP-IDF: Add Component Dependency…"
category = "ESP-IDF"

[[contributes.commands]]
id = "install-clangd"
title = "ESP-IDF: Install esp-clang / Locate clangd Path"
category = "ESP-IDF"

[[contributes.commands]]
id = "reload-env"
title = "ESP-IDF: Re-detect ESP-IDF Environment"
category = "ESP-IDF"

[[contributes.keymaps]]
command = "open"
key = "Ctrl+Alt+E"
mac = "Meta+Alt+E"

[[contributes.views]]
id = "dashboard"
title = "ESP-IDF"
location = "bottom"
group = "esp-idf"
web = "web/index.html"

[[contributes.dialogs]]
id = "new-project"
title = "New ESP-IDF Project"
web = "web/new-project.html"
width = 560
height = 440

[[contributes.dialogs]]
id = "add-dependency"
title = "Add Component Dependency"
web = "web/add-dependency.html"
width = 480
height = 320

[[contributes.settings]]
schema = "settings.schema.json"
title = "ESP-IDF"

[[contributes.statusBar]]
id = "target"
text = "ESP-IDF"
tooltip = "Current ESP-IDF target — click to open the dashboard"
command = "open"
```

> 安装方式约束：**必须全局安装**（从磁盘安装 `.oiplugin` 或 `openidea-plugin link`），不能用 `.openidea/plugins/` 项目插件——后者目前不会在远程项目中运行。

### 1.2 命令 → 行为总表

插件内部操作 id 为 `plugin.espressif.esp-idf.<command id>`：

| command id | 触发方式 | 行为 |
|---|---|---|
| `open` | 命令面板 / 快捷键 Ctrl+Alt+E / 状态栏点击 / 菜单 | `views::reveal("dashboard")`，显示五标签页仪表盘 |
| `new-project` | 命令面板 / 仪表盘按钮 | 打开 `new-project` 对话框（§3.2） |
| `set-target` | 命令面板 / 仪表盘 | `host::pick` 芯片列表 → 确认清除 build → `run_idf(["set-target", chip], Run)` |
| `build` / `flash` | 命令面板 / 仪表盘 | `run_idf([...], Run)`，进度与输出见 §7.3 |
| `monitor` / `menuconfig` | 命令面板 / 仪表盘 | `run_idf([...], Terminal)`（需要 PTY，§2.4） |
| `reconfigure` | 命令面板 / 组件页 | `run_idf(["reconfigure"], Sync)` |
| `add-dependency` | 命令面板 / 组件页 | 打开 `add-dependency` 对话框（§3.3） |
| `install-clangd` | 命令面板 / 仪表盘 | §3.4 流程，产出可复制的 clangd 路径 |
| `reload-env` | 命令面板 | 清空 storage 缓存并重新执行 §2.2 探测 |

### 1.3 `settings.schema.json`（预填来源，见 §7.4）

```json
{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "title": "ESP-IDF",
  "type": "object",
  "properties": {
    "idfPath":       { "type": "string", "default": "",
                       "description": "ESP-IDF root (absolute path inside WSL2). Empty = auto-detect." },
    "idfToolsPath":  { "type": "string", "default": "",
                       "description": "IDF_TOOLS_PATH, defaults to ~/.espressif" },
    "flashPort":     { "type": "string", "default": "",
                       "description": "Serial port, e.g. /dev/ttyUSB0. Empty = auto-detect." },
    "flashBaud":     { "type": "string", "default": "921600" },
    "defaultTarget": { "type": "string", "default": "esp32",
                       "enum": ["esp32", "esp32s2", "esp32s3", "esp32c3", "esp32c6", "esp32h2"] }
  }
}
```

---

## 2. 交付物 2：远程命令执行原语

### 2.1 问题定义

所有 `idf.py` / `idf_tools.py` 调用都发生在 WSL2（插件代码的宿主机器），但要跨过三道坎：

1. SSH exec channel 最小环境 → `idf.py` 不在 PATH；
2. 插件只能**新增**进程环境变量，不能覆盖（登录 shell 里可能有错误的 `IDF_PATH`）；
3. WASM 调用有时长预算（5s / 带 task 60s），`idf.py build` 这类长命令不能在单次调用里阻塞等待。

解法：原语内部拼装一个**包装脚本**，经 `process:bash` 执行；短命令走 `Sync` 通道，长命令走 `Run`/`Terminal` 通道。

### 2.2 ESP-IDF 环境探测 `ensure_idf_env()`

```rust
pub struct IdfEnv {
    pub idf_path: String,        // 如 /home/me/esp/esp-idf
    pub idf_tools_path: String,  // 如 /home/me/.espressif
    pub source: EnvSource,       // Settings | Cache | LoginShell | Scan
}

fn ensure_idf_env() -> Result<IdfEnv, IdfError> {
    // 0) 内存缓存直接命中（实例存活期内）
    if let Some(env) = &CACHED_ENV { return Ok(env.clone()); }

    // 1) 插件设置 esp-idf.idfPath（settings 接口读取）
    if let Some(p) = settings_get("idfPath").filter(|s| !s.is_empty()) {
        let env = IdfEnv { idf_path: p, ..defaults() };
        return validate(env);   // bash 原语: test -f "$p/export.sh"
    }
    // 2) storage 缓存（跨会话/空闲回收后），同样 validate
    if let Some(cached) = host::storage::get("idf_env")?.and_then(|s| serde_json::from_str(&s).ok()) {
        if validate(cached.clone()).is_ok() { CACHED_ENV = Some(cached.clone()); return Ok(cached); }
    }
    // 3) 登录 shell 环境探测（openidea-server 启动时已读取登录 shell 环境，
    //    但为稳妥直接再探一次 login shell）
    if let Ok(out) = run_bash_sync(r#"[ -n "${IDF_PATH:-}" ] && printf '%s' "$IDF_PATH" || true"#) {
        if !out.is_empty() { return validate(IdfEnv::from_idf_path(out)); }
    }
    // 4) 常见路径扫描
    let script = r#"for d in "$HOME/esp/esp-idf" "$HOME/esp-idf" \
                    "$HOME"/esp/v*/esp-idf "$HOME"/esp/*/esp-idf "$HOME"/esp-idf/*/esp-idf; do
                      if [ -f "$d/export.sh" ]; then printf '%s' "$d"; exit 0; fi
                    done; exit 1"#;
    if let Ok(p) = run_bash_sync(script) { return validate(IdfEnv::from_idf_path(p)); }

    Err(IdfError::EnvNotFound)   // UI: 引导用户到 设置 → ESP-IDF 填 idfPath（§5-05）
}
```

探测结果写入 `host::storage::set("idf_env", …)`；`settings-changed` 事件、`reload-env` 命令、或 validate 失败时清缓存。

### 2.3 包装脚本（核心）

```rust
/// 生成包装脚本。esp 前缀变量由插件以【新增】环境变量传入 ——
/// 插件 API 不允许覆盖已有变量，而登录 shell 可能已 export 过错误的 IDF_PATH。
fn wrapper_script() -> String { r#"set -euo pipefail
: "${ESP_IDF_IDF_PATH:?esp-idf plugin: IDF_PATH not passed}"
export IDF_PATH="$ESP_IDF_IDF_PATH"
[ -f "$IDF_PATH/export.sh" ] || { echo "export.sh not found under $IDF_PATH" >&2; exit 127; }
[ -n "${ESP_IDF_TOOLS_PATH:-}" ] && export IDF_TOOLS_PATH="$ESP_IDF_TOOLS_PATH"
# 静默 source：提示性输出暂存到临时文件，失败时才回显，避免污染 stdout
_envlog="$(mktemp)"
if ! . "$IDF_PATH/export.sh" >/dev/null 2>"$_envlog"; then
  echo "[esp-idf] sourcing $IDF_PATH/export.sh failed:" >&2; cat "$_envlog" >&2; exit 126
fi
rm -f "$_envlog"
exec idf.py "$@""#.into() }

fn wrapper_args(env: &IdfEnv, idf_args: &[String]) -> (Vec<String>, Vec<(String, String)>) {
    let args = vec![
        "-c".into(), wrapper_script(),
        "idf.py".into(),            // bash -c 的 $0
        // 之后依次是 idf.py 的参数（构成 "$@"）
    ].into_iter().chain(idf_args.iter().cloned()).collect();
    let env_add = vec![
        ("ESP_IDF_IDF_PATH".into(),      env.idf_path.clone()),
        ("ESP_IDF_TOOLS_PATH".into(),    env.idf_tools_path.clone()),
    ];
    (args, env_add)   // 经 process:bash 执行，cwd = 项目根（宿主默认）
}
```

要点：
- `exec idf.py "$@"` 保证 idf.py 的退出码、信号（Ctrl-C 停止 run）原样透传；
- 一切 IDF 环境问题在此**一次性解决**，各功能模块不再各自处理环境；
- 脚本内不出现用户输入拼接到 shell 的裸文本：所有用户参数走 `$@` 位置参数，天然防注入（与 OpenIDEA 自身 `wsl.exe --exec`/`docker exec` 的位置参数原则一致）。

### 2.4 三条执行通道

```rust
pub enum RunMode {
    /// 短命令（<60s）：run_process 一次性执行，包在 task 里支持取消
    Sync,
    /// 长命令（build/flash/fullclean/install…）：IDE 托管的 run，
    /// 不受 60s 预算限制；run-exited 事件回告结果
    Run,
    /// 交互式（monitor/menuconfig）：键控终端（PTY）
    Terminal,
}

pub struct RunOpts {
    pub cwd: Option<String>,       // None = 项目根
    pub timeout_secs: Option<u64>, // 仅 Sync 通道
    pub on_output: OutputSink,     // OutputChannel("esp-idf") / RunOutput 事件
}

pub fn run_idf(idf_args: &[String], mode: RunMode, opts: RunOpts) -> Result<RunHandle, IdfError> {
    let env = ensure_idf_env()?;
    let (args, env_add) = wrapper_args(&env, idf_args);
    match mode {
        RunMode::Sync => {
            let task = host::begin_task(&format!("idf.py {}", idf_args.join(" ")), /*cancellable*/ true);
            // process 接口：Project::run_process("bash", args, env_add, cwd)
            let out = ctx.project.run_process("bash", &args, &env_add, opts.cwd.clone(), |chunk| {
                if task.is_cancelled() { /* 取消信号传给宿主 */ }
                host::output_append("esp-idf", chunk);   // 复用 Output 通道留痕
            })?;
            drop(task);
            Ok(RunHandle::Done(out))
        }
        RunMode::Run => {
            // run 接口：以「运行」形式启动，出现在 IDE 的 Run/输出视图，
            // 可被用户停止；完成时插件收到 EventKind::RunExited { run, code }
            let run = host::start_run(RunSpec {
                name: format!("ESP-IDF: {}", idf_args.join(" ")),
                program: "bash", args, env: env_add,
                cwd: opts.cwd, output_mode: OutputMode::Pipes,
            })?;
            Ok(RunHandle::Running(run.id()))
        }
        RunMode::Terminal => {
            // 终端接口（API 1.18）：键控终端会话，等价于用户在集成终端里执行，
            // monitor 的 Ctrl-] 退出、menuconfig 的 TUI 均可正常工作
            host::open_terminal_session(&format!("esp-idf-{}", idf_args[0]),
                opts.cwd, "bash", &args, &env_add)?;
            Ok(RunHandle::Terminal)
        }
    }
}
```

通道选择固定表（模块只声明意图，不自己挑通道）：

| 命令 | 通道 | 取消方式 |
|---|---|---|
| `create-project`、`size*`、`reconfigure`、`set-target`、`add-dependency`、探测/读取类 | Sync（60s 预算内，逐块 `task.report` 续期） | task 取消按钮 |
| `build`、`flash`、`fullclean`、`idf_tools.py install esp-clang` | Run | Run 视图停止按钮（SIGINT → bash → idf.py） |
| `monitor`、`menuconfig` | Terminal（PTY） | 关闭终端 / Ctrl-] |

### 2.5 超时与取消

- **Sync**：只用于确定能在 60s 内完成的命令（流式输出每块 `task.report` 续期）；预检脚本（`test -e`、`uname`、端口探测）另设 10s 短超时。超预算未完成的 → 返回 `IdfError::SyncBudgetExceeded`，UI 建议改走 Run 通道（内部自动重发）。
- **Run/Terminal**：无插件侧超时；「取消」即 IDE 原生的停止 run / 关闭终端。`run-exited`/`terminal-exited` 事件驱动状态收尾（§7.3），不阻塞任何 WASM 调用。

### 2.6 与 `remote_invoke` 的关系（对齐提示词的架构描述）

从桌面端视角，整条链路即：**webview 按钮 → 插件 WASM（服务端）→ `Host::run_process`/run/terminal → `bash -c wrapper` → `idf.py`**。插件的视图、通知、状态栏、终端照常显示在桌面窗口——`remote_invoke`/`event` 通知是 OpenIDEA 在这条链路下自动完成的 RPC 细节（`src/platform/remote.ts` 命令路由 + JSON-RPC over SSH exec channel），插件不感知也不重复造轮子。

---

## 3. 交付物 3：功能模块核心逻辑

### 3.1 模块 1：idf.py 命令文档查询

数据结构（`include_str!("data/commands.json")` 内嵌，激活时解析一次）：

```rust
#[derive(Serialize, Deserialize)]
pub struct IdfCommandDoc {
    pub id: &'static str,          // "create-project"
    pub category: Category,        // Project | Build | Flash | Config | Components | Analysis
    pub syntax: &'static str,      // "idf.py create-project <name> [--path <dir>] [--cpp]"
    pub summary: &'static str,     // 一句话说明
    pub args: Vec<ArgDoc>,         // 参数表
    pub example: &'static str,     // 可直接执行的示例
    pub warns: Vec<&'static str>,  // 如 set-target 会清空 build
}
pub struct ArgDoc { pub flag: String, pub required: bool, pub desc: String, pub placeholder: String }
```

内置 12 条命令参考数据（满足提示词覆盖要求）：

| id | 语法 | 关键说明 |
|---|---|---|
| `create-project` | `idf.py create-project <name> [--path <dir>] [--cpp]` | `--cpp` 生成 `<name>.cpp`，`app_main` 保持 C 链接（`extern "C"`） |
| `set-target` | `idf.py set-target <target>` | ⚠️ 会删除 `build/` 并重新生成 `sdkconfig`（执行前 UI 需确认） |
| `build` | `idf.py build` | 产物在 `build/`，含 `compile_commands.json`（clangd 依赖） |
| `clean` | `idf.py clean` | 只清理构建产物，保留配置 |
| `fullclean` | `idf.py fullclean` | ⚠️ 删除整个 `build/` |
| `flash` | `idf.py -p <port> [-b <baud>] flash` | 端口/波特率从设置与探测预填（§7.4） |
| `monitor` | `idf.py -p <port> monitor` | Terminal 通道；`Ctrl-]` 退出 |
| `menuconfig` | `idf.py menuconfig` | Terminal 通道（TUI 需要 PTY） |
| `add-dependency` | `idf.py add-dependency "<namespace/name[=version]>" [--component=<name>]` | 默认作用于 `main` 组件；版本省略时即 `*` |
| `reconfigure` | `idf.py reconfigure` | 让组件管理器重新计算依赖树 |
| `size` 系列 | `idf.py size` / `size-components` / `size-files` | 固件体积分析 |
| `create-component` | `idf.py create-component <name>` | 在当前工程内新建组件 |

执行流：详情卡片 → 用户在卡片内编辑参数（每个 ArgDoc 有 placeholder）→「执行此命令」按钮 →
1. 客户端按 `required` 校验缺参，缺失时 `host::input` 逐项补问；
2. `set-target`/`fullclean` 这类带 `warns` 的命令先 `host::confirm`；
3. 查 §2.4 固定表选通道，调 `run_idf(args, mode, opts)`；
4. 结果按 §7.3 状态机回推页面。

### 3.2 模块 2：新建空白工程

```
new-project 对话框输入：name / path / [x] C++
    │
    ├─ 正则校验 name（^[A-Za-z_][A-Za-z0-9_-]*$，防注入与非法目录名）
    │
    ├─ 预检（Sync 原语，只读）:
    │    bash: test -e "<path>/<name>" && echo EXISTS
    │    ├─ EXISTS → host::confirm("目录已存在：覆盖将失败（idf.py 拒绝非空目录）。换名 / 换路径 / 继续？")
    │    └─ 不存在 → 继续
    │
    ├─ 执行: idf.py create-project <name> --path <path> [--cpp]   （Sync）
    │    成功输出: "Project has been successfully created ..."，解析实际路径 <path>/<name>
    │
    ├─ set-target 提示: 新工程未设 target，弹 host::pick(esp32/s3/c3/c6/h2/s2)
    │    → run_idf(["set-target", target], Run)
    │
    └─ 成功页展示 WSL2 侧绝对路径 + 两个按钮:
         · "在 IDE 中打开"  → ide.commands 原生 open_project(<wsl 路径>)（远程路径=桌面端打开 WSL 远程窗口）
         · "设为当前项目"   → 同上，仅措辞差异（open_project 是本地命令，始终在桌面端执行）
```

```rust
fn new_project(name: String, path: String, cpp: bool) -> Result<(), IdfError> {
    validate_project_name(&name)?;
    let target_dir = format!("{}/{}", path.trim_end_matches('/'), name);
    // 目录已存在预检走原语而不是插件 fs API —— 项目外的读取不需要任何 fs 能力
    let exists = run_bash_sync(&format!("test -e {:?} && echo EXISTS || echo OK", target_dir))? == "EXISTS";
    if exists && !host::confirm("目录已存在", "该目录已存在，idf.py 将拒绝在非空目录创建工程。仍要继续吗？")? {
        return Ok(());
    }
    let mut args = vec!["create-project".into(), name, "--path".into(), path];
    if cpp { args.push("--cpp".into()); }
    let out = run_idf(&args, RunMode::Sync, RunOpts::default())?;   // 快命令，秒级
    host::notify(Info, "工程已创建", &format!("{}\n点击“在 IDE 中打开”继续。", target_dir))?;
    // open_project 是始终在桌面端运行的命令；通过 ide.commands 像用户一样触发
    if granted("ide.commands") { ctx.invoke_ide_command("open_project", &[("path", target_dir)])?; }
    Ok(())
}
```

### 3.3 模块 3：当前项目组件可视化管理

**数据源**：项目内 `main/idf_component.yml`（项目文件读取无需额外能力）。文件不存在 → 空状态 +「添加第一个依赖」。

```yaml
## main/idf_component.yml（组件管理器清单，示例）
dependencies:
  espressif/mdns: "^1.2"
  espressif/esp_lcd_touch_ft5x06: "*"
```

**添加**（对话框或列表页按钮）：

```rust
fn add_dependency(spec: String, component: Option<String>) -> Result<(), IdfError> {
    // 客户端正则预校验: ^[\w.-]+/[\w.-]+(=[*^~<>=!0-9A-Za-z., -]+)?$
    // 省略版本 = "*"（任意版本）
    let mut args = vec!["add-dependency".into(), spec];
    if let Some(c) = component { args.push(format!("--component={c}")); }
    run_idf(&args, RunMode::Run, RunOpts::default())?;  // 可能联网拉取组件 → Run 通道
    // add-dependency 会自己写入 idf_component.yml；run-exited(code=0) 后 files-changed
    // 事件自然触发列表刷新；再补一次 reconfigure 同步依赖树
    after_success(|_| run_idf(&["reconfigure".into()], RunMode::Sync, RunOpts::default()))
}
```

**删除**（忠实还原 ESP-IDF 实际机制——没有 `remove-dependency` 命令）：

```rust
fn remove_dependency(dep: &str, purge_managed: bool) -> Result<(), IdfError> {
    let path = "main/idf_component.yml";
    let original = ctx.project.read_file(path)?;
    // 1) 行级编辑：删除 dependencies 下对应条目（含其续行），最大限度保留注释与顺序
    let edited = yaml_remove_entry(&original, dep)
        .ok_or(IdfError::DepNotListed)?;
    ctx.project.write_file(path, &edited)?;          // 项目内写文件（受信任项目）
    // 2) 删除组件管理器锁文件，让依赖树重新求解
    run_bash_sync("rm -f dependencies.lock main/dependencies.lock")?;
    // 3) reconfigure 让组件管理器重新计算依赖
    match run_idf(&["reconfigure".into()], RunMode::Sync, RunOpts::default()) {
        Ok(_) => {}
        Err(e) => {   // 回滚，绝不留下损坏的清单
            ctx.project.write_file(path, &original)?;
            return Err(e.context("reconfigure 失败，已回滚 idf_component.yml"));
        }
    }
    host::notify(Info, "已移除依赖", "已执行 reconfigure 同步依赖树。")?;
    // 4) managed_components 不主动删除（用户可能手改过）；
    //    UI 勾选 purge_managed 时才另行确认:
    if purge_managed && host::confirm("彻底清理?", "将删除 managed_components/<dep> 目录，该目录如被手动修改过会丢失。")? {
        run_bash_sync(&format!("rm -rf managed_components/{dep}"))?;
    }
    Ok(())
}
```

UI 上该操作文案统一为「**移除依赖**」，执行后固定提示「已执行 reconfigure 同步依赖树」。

### 3.4 模块 4：安装 esp-clang 并返回路径

路径**不硬编码**，三级定位：

```rust
fn locate_esp_clangd() -> Result<String, IdfError> {
    let env = ensure_idf_env()?;
    // A) idf_tools.py 权威查询（不同 IDF 版本里工具 id 可能是 esp-clang / clangd / esp-clangd）
    let listing = run_idf_tools_sync("list --json")?;          // python $IDF_PATH/tools/idf_tools.py
    if let Some(p) = find_clangd_in_listing(&listing) {        // 递归找 name/id 含 "clang" 且 installed 的工具路径
        return Ok(p);                                          // 形如 .../esp-clang/esp-18.1.2_20240912/esp-clang/bin/clangd
    }
    // B) 未安装 → 安装（耗时、联网 → Run 通道）
    run_idf_tools_run("install esp-clang")
        .or_else(|_| run_idf_tools_run("install clangd"))?;    // 两个候选工具名都试
    // C) 兜底扫描 $IDF_TOOLS_PATH/tools
    let scan = r#"find "${IDF_TOOLS_PATH:-$HOME/.espressif}/tools" \
                  -maxdepth 7 -type f -name clangd -executable -print -quit"#;
    run_bash_sync(scan)?.trim().pipe(|p| if p.is_empty() { Err(IdfError::ClangdNotFound) } else { Ok(p.into()) })
}
```

定位成功后（dashboard 展示 + 一键复制，§6 给出最终格式）：

```rust
fn report_clangd(path: &str) {
    let snippet = format!(r#"{{"clangd.path": "{path}"}"#);   // 完整版见 §6
    if granted("clipboard") { host::copy_to_clipboard(&snippet).ok(); }
    host::storage::set("clangd_path", path)?;
    host::notify(Info, "esp-clang 已就绪", "路径已复制。请粘贴到语言服务器(clangd)设置；\
        并建议启用 --query-driver=**（见详情）。")?;
}
```

未找到时的失败归因面板（对应 §5-15）：网络（GitHub/Espressif 下载源不可达，建议镜像或代理）、权限（`~/.espressif` 不可写）、IDF 版本不含该工具（老于 v5.1 的 IDF 无 esp-clang，建议升级或手动安装 LLVM clangd 并填路径）。

### 3.5 模块 5：常见外设速查

数据内嵌（§4），dashboard「外设」标签页左侧列表 + 右侧卡片；「复制头文件」「复制骨架」按钮 → postMessage → `host::copy_to_clipboard`（无 `clipboard` 能力时按钮置灰并提示到权限页授权）。I2C 卡片带旧 API 迁移提示；若用户打开了含 `driver/i2c.h` 的文件（`on-file:**/i2c*.c` 可选激活），可弹一次性迁移通知（§5-24）。

---

## 4. 交付物 4：外设速查数据结构与卡片

### 4.1 数据结构定义

```rust
#[derive(Serialize, Deserialize)]   // include_str!("data/peripherals.json") 内嵌
pub struct PeripheralCard {
    pub id: String,                    // "gpio"
    pub title: String,                // "GPIO 数字输入输出"
    pub headers: Vec<String>,         // ["driver/gpio.h"]
    pub component: String,            // 需在 CMakeLists REQUIRES 的驱动组件名,如 "esp_driver_gpio"
    pub since: Option<String>,        // API 起始版本,如 "≥ v5.0"
    pub functions: Vec<FnDoc>,
    pub skeleton: String,             // 最小可编译调用骨架(C)
    pub notes: Vec<String>,           // 陷阱/迁移提示
}
pub struct FnDoc { pub sig: String, pub desc: String }
```

```json
// data/peripherals.json（节选结构示意）
{ "cards": [
  { "id": "gpio", "title": "GPIO 数字输入输出",
    "headers": ["driver/gpio.h"], "component": "esp_driver_gpio", "since": null,
    "functions": [
      { "sig": "esp_err_t gpio_config(const gpio_config_t *cfg)", "desc": "按 gpio_config_t 批量配置引脚（方向/上下拉/中断）" },
      { "sig": "esp_err_t gpio_set_level(gpio_num_t gpio_num, uint32_t level)", "desc": "输出电平" },
      { "sig": "int gpio_get_level(gpio_num_t gpio_num)", "desc": "读取输入电平" }
    ],
    "skeleton": "...见下...", "notes": [] }
] }
```

### 4.2 GPIO 卡片（完整）

- **头文件**：`#include "driver/gpio.h"`　**组件**：`esp_driver_gpio`（v5.x 拆分后的驱动组件名）
- **核心函数**：`gpio_config()` / `gpio_set_level()` / `gpio_get_level()`
- **最小骨架**：

```c
#include "driver/gpio.h"
#include "esp_err.h"

#define LED_PIN GPIO_NUM_2

void app_main(void)
{
    gpio_config_t io = {
        .pin_bit_mask = 1ULL << LED_PIN,   // 位掩码，一次可配多脚
        .mode         = GPIO_MODE_OUTPUT,
        .pull_up_en   = GPIO_PULLUP_DISABLE,
        .pull_down_en = GPIO_PULLDOWN_DISABLE,
        .intr_type    = GPIO_INTR_DISABLE,
    };
    ESP_ERROR_CHECK(gpio_config(&io));      // 1. 配置
    gpio_set_level(LED_PIN, 1);             // 2. 输出操作
    // 输入方向: gpio_get_level(LED_PIN)
}
```

### 4.3 I2C 卡片（完整，新 API v5.x+）

- **头文件**：`#include "driver/i2c_master.h"`　**组件**：`esp_driver_i2c`　**since**：≥ v5.0（新 API）
- **核心函数**：`i2c_new_master_bus()` / `i2c_master_bus_add_device()` / `i2c_master_transmit()` / `i2c_master_receive()`（另有复合 `i2c_master_transmit_receive()`）
- **最小骨架**：

```c
#include "driver/i2c_master.h"
#include "esp_err.h"

#define SDA_PIN  GPIO_NUM_6
#define SCL_PIN  GPIO_NUM_7
#define DEV_ADDR 0x48

void app_main(void)
{
    // 1. 总线
    i2c_master_bus_config_t bus_cfg = {
        .i2c_port = I2C_NUM_0,
        .sda_io_num = SDA_PIN, .scl_io_num = SCL_PIN,
        .clk_source = I2C_CLK_SRC_DEFAULT,
        .glitch_ignore_cnt = 7,
        .flags.enable_internal_pullup = true,
    };
    i2c_master_bus_handle_t bus;
    ESP_ERROR_CHECK(i2c_new_master_bus(&bus_cfg, &bus));
    // 2. 设备
    i2c_device_config_t dev_cfg = {
        .dev_addr_length = I2C_ADDR_BIT_LEN_7,
        .device_address = DEV_ADDR,
        .scl_speed_hz = 400000,
    };
    i2c_master_dev_handle_t dev;
    ESP_ERROR_CHECK(i2c_master_bus_add_device(bus, &dev_cfg, &dev));
    // 3. 收发
    uint8_t wr[2] = { 0x00, 0x55 };
    ESP_ERROR_CHECK(i2c_master_transmit(dev, wr, sizeof(wr), -1));
    uint8_t rd[1];
    ESP_ERROR_CHECK(i2c_master_receive(dev, rd, sizeof(rd), -1));
}
```

- **notes（迁移提示）**：`driver/i2c.h` 旧 API（`i2c_param_config` / `i2c_driver_install`）已标记 **deprecated**，v5.x 新项目一律使用 `driver/i2c_master.h` 总线-设备句柄模型。

### 4.4 PWM/LEDC 与 UART 卡片（同样结构填充）

**LEDC（PWM）** — 头文件 `driver/ledc.h`，组件 `esp_driver_ledc`；函数 `ledc_timer_config()` → `ledc_channel_config()` → `ledc_set_duty()` → `ledc_update_duty()`；骨架顺序：定时器 → 通道 → 设占空比 → 更新：

```c
#include "driver/ledc.h"
ledc_timer_config_t tim = {
    .speed_mode = LEDC_LOW_SPEED_MODE,      // ESP32-C3/S3/C6 只有低速模式
    .duty_resolution = LEDC_TIMER_8_BIT,
    .timer_num = LEDC_TIMER_0, .freq_hz = 5000, .clk_cfg = LEDC_AUTO_CLK,
};
ESP_ERROR_CHECK(ledc_timer_config(&tim));
ledc_channel_config_t ch = {
    .gpio_num = 2, .speed_mode = LEDC_LOW_SPEED_MODE,
    .channel = LEDC_CHANNEL_0, .timer_sel = LEDC_TIMER_0, .duty = 0, .hpoint = 0,
};
ESP_ERROR_CHECK(ledc_channel_config(&ch));
ledc_set_duty(LEDC_LOW_SPEED_MODE, LEDC_CHANNEL_0, 128);   // 8bit 分辨率下 128≈50%
ledc_update_duty(LEDC_LOW_SPEED_MODE, LEDC_CHANNEL_0);
```

**UART** — 头文件 `driver/uart.h`，组件 `esp_driver_uart`；函数 `uart_param_config()` → `uart_set_pin()` → `uart_driver_install()` → `uart_write_bytes()` / `uart_read_bytes()`；骨架顺序：参数 → 引脚 → 驱动 → 收发：

```c
#include "driver/uart.h"
const uart_config_t cfg = {
    .baud_rate = 115200, .data_bits = UART_DATA_8_BITS,
    .parity = UART_PARITY_DISABLE, .stop_bits = UART_STOP_BITS_1,
    .flow_ctrl = UART_HW_FLOWCTRL_DISABLE, .source_clk = UART_SCLK_DEFAULT,
};
ESP_ERROR_CHECK(uart_param_config(UART_NUM_1, &cfg));
ESP_ERROR_CHECK(uart_set_pin(UART_NUM_1, /*TX*/4, /*RX*/5, UART_PIN_NO_CHANGE, UART_PIN_NO_CHANGE));
ESP_ERROR_CHECK(uart_driver_install(UART_NUM_1, 2048, 0, 0, NULL, 0));
uart_write_bytes(UART_NUM_1, "hello", 5);
uint8_t buf[64];
int n = uart_read_bytes(UART_NUM_1, buf, sizeof(buf), pdMS_TO_TICKS(100));
```

> SPI / ADC / Timer / RMT 等卡片按同一结构扩展，数据文件与代码解耦，后续发版只需改 `data/peripherals.json`。

---

## 5. 交付物 5：错误处理与边界情况清单

| # | 场景 | 检测点 | 处理与用户提示 |
|---|---|---|---|
| 01 | 在**本地（非远程）窗口**使用插件 | 首次原语调用先探 `uname -s`（Sync, 10s） | 非 Linux（本地 Windows 项目）→ 明确提示「本插件面向 SSH/WSL2 远程项目」，提供打开远程项目指引 |
| 02 | 当前项目未受信任 | `run_process` 被拒（进程在受信任项目根运行） | 提示信任当前项目后重试 |
| 03 | `process:bash` 未授权/被撤销 | `Error::Denied("process:bash")` | 通知附「查看权限」按钮 → `host::open_permissions()`；缺此能力时所有模块降级为只读文档 |
| 04 | bash 内容哈希变化（升级/被替换） | 宿主拒绝启动 | 提示走「设置 › 插件 › 批准新文件」流程 |
| 05 | IDF 环境未找到（探测四级全失败） | `ensure_idf_env` → `EnvNotFound` | 引导到 设置 › ESP-IDF 填 `idfPath`，附探测日志 |
| 06 | `source export.sh` 失败（python 虚拟环境缺失等） | wrapper 退出码 **126** + env 日志 | 回显 env 日志原文，建议在 WSL2 内先执行 `$IDF_PATH/install.sh` |
| 07 | `idf.py: command not found` | 退出码 **127** | 指向 06 的同一修复路径（export.sh 未生效），附执行过的完整命令行供排查 |
| 08 | 目标芯片未设置（build 失败含 `Target ... not set` / `sdkconfig` 缺失） | Run 输出正则匹配 | 通知附「运行 set-target」快捷动作（从 `defaultTarget`/常用列表预选） |
| 09 | `set-target` 清空 build 的副作用 | 文档 warns + 执行前 `host::confirm` | 明确告知将清除 `build/` 并重新生成 `sdkconfig` |
| 10 | create-project 目标目录已存在 | 预检 `test -e` | 确认或换名/换路径；idf.py 本身拒绝非空目录，错误原文回显 |
| 11 | add-dependency 网络/源失败（GitHub、组件注册表不可达） | Run 退出码 ≠0 | 展示 stderr 原文；建议检查 WSL2 网络代理 / 组件管理器镜像配置 |
| 12 | add-dependency 输入语法非法（缺 `namespace/`） | 客户端正则 + 服务端退出码 | 输入框即时红字提示格式 `namespace/name[=version]` |
| 13 | 删除依赖后 reconfigure 失败 | Sync 通道错误 | **自动回滚** `idf_component.yml`（内存保留原文），展示失败原因（常见：`managed_components` 残留冲突） |
| 14 | `managed_components` 中有用户手改内容 | 删除流程默认不触碰 | 仅当用户勾选「彻底清理」并二次确认后才 `rm -rf managed_components/<dep>` |
| 15 | esp-clang 安装失败 | `idf_tools.py install` 退出码 + 扫描为空 | 归因面板：网络（下载源不可达）/ 权限（`~/.espressif` 不可写）/ IDF 版本不含（< v5.1 无 esp-clang，建议升级或手装 LLVM clangd） |
| 16 | esp-clang 路径随 IDF 升级变化 | 每次按需重新定位；storage 缓存使用前 `test -x` 验证 | 缓存失效自动重扫，不硬编码、不盲信缓存 |
| 17 | flash/monitor 无串口 | `ls /dev/ttyUSB* /dev/ttyACM*` 为空 | 提示：WSL2 需 `usbipd attach`，且用户需在 `dialout` 组；提供命令示例 |
| 18 | 串口被占用（monitor 报 cannot open） | Run/终端 stderr | 提示关闭占用会话（另一个 monitor、minicom 等） |
| 19 | 路径含空格/中文 | 客户端校验 + 生成命令前检测 | 所有路径走位置参数 `$@` 不拼接 shell 文本；含空格路径警告 WSL2/工具链兼容风险 |
| 20 | build 长时间运行 | Run 通道不受 60s 预算限制 | 取消 = IDE 原生停止 run（SIGINT 传导至 idf.py）；UI 不阻塞 |
| 21 | `run.output` 未授权 | `Error::Denied("run.output")` | 输出降级：仅显示完成状态与退出码，提示授权后可流式查看 |
| 22 | 插件实例被空闲回收（5 分钟）/ 服务器空闲退出 | 生命周期事件 | 环境缓存持久化在 `host::storage`；重新激活时重建内存态，用户无感 |
| 23 | `sdkconfig` 不存在（新工程未配置） | 预填读取失败 | 状态栏 target 显示 `?`，预填改用 `defaultTarget` 设置值 |
| 24 | I2C 使用旧 API | `on-file` 打开含 `driver/i2c.h` 的文件（可选激活） | 一次性通知：旧 API 已 deprecated，附新 API 卡片跳转（不重复骚扰，storage 记录已提示） |
| 25 | 以项目插件方式安装 | `openidea-plugin check` + 安装文档说明 | 明确告知：项目插件当前不能在远程项目运行，须全局安装 |
| 26 | `idf_tools.py` 命中 60s 预算（install 大包） | Sync 预算超限错误 | 自动改派 Run 通道重发（§2.5），无需用户干预 |

---

## 6. 交付物 6：clangd 配置最终输出格式

定位成功后，dashboard 与通知给出**可直接粘贴**的配置片段（JSON 键名固定，路径为 WSL2 内绝对路径占位符）：

```json
{
  "clangd.path": "/home/<user>/.espressif/tools/esp-clang/esp-<version>/esp-clang/bin/clangd",
  "clangd.arguments": [
    "--query-driver=**",
    "--compile-commands-dir=build",
    "--background-index"
  ]
}
```

说明（在 UI 中随片段展示）：
1. `clangd.path` —— 填 **WSL2 侧探测到的绝对路径**（典型：`…/tools/esp-clang/esp-<version>/esp-clang/bin/clangd`；较新 IDF 也可能位于 `tools/clangd/…` 或 `tools/esp-clangd/…`，以 §3.4 探测结果为准）。
2. `--query-driver=**` —— **必须加**：允许 clangd 调用交叉编译驱动（`riscv32-esp-elf-gcc` / `xtensa-esp-elf-gcc`）查询系统头文件路径，否则满屏 `stddef.h not found`。
3. `--compile-commands-dir=build` —— ESP-IDF 构建在 `build/compile_commands.json` 生成符号库；**需先成功 build 一次**，UI 在未 build 时提示。
4. 项目内替代方案（不依赖 IDE 设置）：`.clangd` 文件——

```yaml
# .clangd（放在工程根目录）
CompileFlags:
  Add: [--query-driver=**]
```

5. 「复制配置」按钮 = `host::copy_to_clipboard(snippet)`；`clipboard` 能力被拒时降级为纯文本展示 + 手动选择。

---

## 7. UI 与交互要求

### 7.1 仪表盘（`dashboard` 视图，bottom 工具窗）

```
ESP-IDF ── [命令参考] [新建工程] [组件依赖] [esp-clang] [外设速查] ──────────────
│ 左：分类树         │ 右：详情卡片                                    │
│ ▸ 工程             │   build  ▸ 语法 / 参数表 / 一句话说明 / 示例      │
│ ▸ 构建             │   [参数编辑区…（占位预填）]                       │
│ ▸ 烧录/监控         │   [执行此命令]  [复制示例]   ← 状态徽标: ●执行中  │
│ ▸ 配置             │   ⚠ set-target 会清除 build 并重新生成 sdkconfig  │
│ ▸ 组件             │                                                │
│ ▸ 体积分析           │   ▸ 失败时：可折叠「WSL2 原始输出」               │
```

各标签页：**命令参考**（左列表+右卡片，见上）；**新建工程**（内嵌向导 + `new-project` 对话框共用逻辑）；**组件依赖**（表格：依赖 / 版本约束 / 来源，行内「移除依赖」「彻底清理」开关，空态引导）；**esp-clang**（状态：未安装/安装中/已就绪 + 路径 + §6 片段 + 复制按钮 + 失败归因面板）；**外设速查**（左外设列表 + 右卡片 + 「复制头文件」「复制骨架」）。

### 7.2 webview ↔ 插件消息协议 v1

带版本信封（对齐 OpenIDEA webview 的 postMessage 沙箱模型；页面无网络、无 IDE API，只有 postMessage）：

| 方向 | op | 载荷 | 说明 |
|---|---|---|---|
| 页→插件 | `hello` | – | 请求全量快照 |
| 页→插件 | `visibility` | `{visible}` | 驱动轮询/取消（不活跃时不空转） |
| 页→插件 | `exec` | `{commandId, args, mode?}` | 卡片「执行此命令」 |
| 页→插件 | `cancel` | `{taskId}` | 取消 Sync 任务 |
| 页→插件 | `new-project` | `{name, path, cpp}` | 向导提交 |
| 页→插件 | `add-dep` | `{spec, component?}` | 添加依赖 |
| 页→插件 | `remove-dep` | `{dep, purgeManaged}` | 移除依赖 |
| 页→插件 | `install-clangd` | – | §3.4 流程 |
| 页→插件 | `copy` | `{text}` | 复制头文件/骨架/配置片段 |
| 插件→页 | `snapshot` | `{v, env, target, port, baud, commands, peripherals, deps, clangd, states}` | 全量状态 |
| 插件→页 | `exec-state` | `{taskId, phase: running\|ok\|fail, exitCode, stdout, stderr}` | 每命令状态机；stderr 可折叠原文 |
| 插件→页 | `notice` | `{level, text, action?}` | 权限缺失/环境问题引导 |

入站严格校验（未知 op / 类型不符直接丢弃），出站 `v: 1`。

### 7.3 状态反馈

- 每个远程操作显示三态徽标：**执行中**（task/run id 关联 + 可取消）/ **成功**（退出码 0 + 耗时）/ **失败**（退出码 + 可折叠的 WSL2 原始 stderr——绝不只显示「执行失败」）。
- 全部命令日志额外落入插件 Output 通道 `esp-idf`（`host::output_append`，1 MiB 环形缓冲，可 `output_reveal`），供事后翻查。
- build/flash 的完成回告走 `run-exited` 事件 → 通知 + 状态栏 target 徽标刷新。

### 7.4 参数预填（减少输入）

| 参数 | 来源优先级 |
|---|---|
| 目标芯片 | `sdkconfig` 中 `CONFIG_IDF_TARGET=` → 插件设置 `defaultTarget` |
| 串口 | 插件设置 `flashPort` → 探测 `ls /dev/ttyUSB* /dev/ttyACM*`（Sync 原语） |
| 波特率 | 插件设置 `flashBaud`（默认 921600） |
| 工程路径（新建工程） | 当前项目父目录 |
| IDF_PATH / IDF_TOOLS_PATH | §2.2 探测缓存 |

---

## 8. 实施路线图与测试

### 8.1 里程碑

| M | 内容 | 验收 |
|---|---|---|
| M1 | §2 原语 + 命令参考（只读+执行） | WSL2 真机：探测→build 一次成功；mock host 单测全绿 |
| M2 | 新建工程 + 设置页 + 状态栏 | create-project → set-target → 「在 IDE 中打开」全链路 |
| M3 | 组件依赖管理 | 添加/移除/reconfigure/回滚；含 managed_components 确认流 |
| M4 | esp-clang 安装与路径 + §6 输出 | 三个 IDF 版本（5.1/5.3/5.5）路径全部正确产出 |
| M5 | 外设速查 + i18n（`locales/zh-CN.json`）+ 打磨 | 复制按钮、迁移提示；`openidea-plugin check` 通过 |

### 8.2 测试策略

- **单元**：SDK 自带 mock host（`cargo test`）——wrapper 参数拼装、yaml 行级编辑/回滚、`idf_tools.py --json` 解析、消息协议校验、命令文档数据完整性。
- **静态**：`openidea-plugin check`（manifest/能力/贡献点按安装规则校验）→ `openidea-plugin build`（wasm32-wasip2）→ `link` 进 IDE 手测。
- **手测矩阵**：Windows 桌面 × SSH→WSL2（Ubuntu 22.04/24.04）× ESP-IDF（5.1 / 5.3 / 5.5）× 目标（esp32 / esp32c3 / esp32s3）；另测：非远程窗口拒绝路径、未信任项目、`process:bash` 撤销、断线重连后 storage 缓存命中。

### 8.3 打包

```
espressif.esp-idf/
├─ plugin.toml  settings.schema.json  icon.svg
├─ dist/plugin.wasm            # cargo build --target wasm32-wasip2 产物
├─ web/  index.html  new-project.html  add-dependency.html
├─ data/ commands.json  peripherals.json
└─ locales/ zh-CN.json
```

`openidea-plugin build` 产出 `.oiplugin` → 全局安装（设置 › 插件 › 从插件包文件安装）→ 授权 `process:bash` 等能力 → 打开远程项目窗口即可用。

---

## 附：与提示词约束的对照检查

| 约束 | 落点 |
|---|---|
| 所有 idf.py 操作经内部远程原语、在 WSL2 侧执行 | §2 `run_idf`（插件本身即运行于 WSL2 侧服务端，链路即 `remote_invoke` → ide-host → bash） |
| SSH exec 最小环境 / source export.sh / 定位 IDF_PATH | §2.2、§2.3（wrapper 显式加载；`idf.py not found` 归入 §5-07） |
| 命令参考 12 条含语法/参数/说明/示例/一键执行 | §3.1 |
| create-project 流程 + 重名确认 + 打开工程 | §3.2 |
| 组件管理：idf_component.yml 读取、add-dependency、删除=改 yml + lock + reconfigure、managed_components 保护 | §3.3 |
| esp-clang 不硬编码路径 + idf_tools.py/扫描 + 可粘贴片段 + query-driver 提示 | §3.4、§6 |
| 外设速查：头文件/组件/函数/骨架 + 复制按钮 + I2C 新 API 迁移提示 | §3.5、§4 |
| 执行状态三态 + 可折叠原始错误 | §7.3 |
| 耗时命令取消/超时不阻塞 UI | §2.5（Run/Terminal 通道 + task 取消） |
| 参数预填（sdkconfig/默认值） | §7.4 |
