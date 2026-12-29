# ESP-IDF for OpenIDEA

ESP-IDF 可视化助手插件，面向 **SSH → WSL2 远程开发** 场景：桌面端 OpenIDEA 通过远程开发连接 WSL2，本插件在 WSL2 侧完成所有 ESP-IDF 操作（插件代码随连接同步到 `openidea-server`，在项目所在机器上运行）。

功能：

1. **idf.py 命令参考**：14 条常用命令的语法/参数/示例，卡片内编辑参数一键执行；monitor / menuconfig 自动在终端（PTY）中打开。
2. **新建空白工程**：`idf.py create-project` 向导，支持 C++、set-target 跟进、完成后一键在 IDE 中打开。
3. **组件依赖管理**：读取 `main/idf_component.yml`，添加走 `idf.py add-dependency`；移除忠实还原 ESP-IDF 实际机制（编辑清单 → 删 `dependencies.lock` → `idf.py reconfigure`），失败自动回滚，`managed_components` 仅在确认后清理。
4. **esp-clang 安装与定位**：`idf_tools.py install esp-clang` → 扫描定位 `clangd` 绝对路径 → 生成可直接粘贴的 `clangd.path` 配置片段（含 `--query-driver=**`）。
5. **外设速查**：18 张卡片（GPIO/LEDC/UART/I2C/SPI/I2S/GPTimer/PCNT/MCPWM/RMT/DAC/ANA_CMPR/TSENS/SDMMC/SDSPI/SDM/PARLIO/USB-Serial-JTAG），每张含头文件、`esp_driver_xxx` 驱动组件、核心函数与最小骨架；**一键把对应组件写入 `main/CMakeLists.txt`**（解析 `idf_component_register`，追加到已有 `PRIV_REQUIRES`/`REQUIRES`，没有则新建，已存在不重复写）。
6. **串口点选**：仪表盘顶部的串口下拉实时列出 WSL2 里的 `/dev/ttyUSB*`、`/dev/ttyACM*`（附 USB 产品名与 VID:PID），点击即切换并记住选择；`flash` 卡片自动带入 `-p`/`-b`。'刷新串口' 重新扫描。
7. **一键修复 USB 烧录环境（espfix）**：仪表盘顶部「一键修复 USB 烧录环境」按钮会向 `~/.bashrc` 追加 `alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'`（幂等），并立即执行同样的 chmod；若 sudo 需要密码会自动打开终端让你输入。**每次执行 flash 前**插件都会自动先跑一遍 espfix（`chmod 666` → `sudo -n chmod`，免密时完全无感；仍需密码时会开终端提示授权后再烧录）。顶部 `USB 可烧录 / USB 权限未修复` 状态块实时反映串口可写性。命令面板也有 `ESP-IDF: Fix USB Flashing Environment (espfix)`。
8. **项目类型感知（仅 ESP-IDF 项目生效）**：打开 STM32 等非 ESP-IDF 项目时，插件不显示任何命令/状态栏/仪表盘入口，也不会被加载。四层防护：① `plugin.toml` 里所有入口的 `when`（`workspaceContains` 检测 `sdkconfig` / `sdkconfig.defaults` / `idf_component.yml` / `main/idf_component.yml` / `dependencies.lock`，或 `CMakeLists.txt` + `main/CMakeLists.txt`）；② `activation` 只保留用户触发的 `on-command:*`、`on-view:dashboard` 及 ESP-IDF 专属文件的 `on-file:`，不含任何 `on-event:*`；③ `activate` 不注册任何全局状态；④ Rust 守卫 `gate::ensure_esp_idf_project` 在每个命令和仪表盘消息入口做内容级复核（读 `CMakeLists.txt` 是否含 `IDF_PATH` / `idf_component_register` / `project.cmake` / `idf.py`）。唯一的例外是 **`ESP-IDF: New Project…`**：它要在空目录或任意项目里也能用（创建工程的入口），所以不加 `when`。

## 安装（全局安装，不能作为项目插件）

项目插件（`.openidea/plugins/`）目前不会在远程项目中运行，请使用以下任一方式：

```bash
openidea-plugin build          # 产出 dist/plugin.wasm 并校验
openidea-plugin link .         # 开发期链接：从文件夹直接加载
# 或
openidea-plugin pack .         # 产出 espressif.esp-idf-0.1.0.oiplugin
```

然后在 OpenIDEA **设置 › 插件** 中允许本插件的权限：

| 能力 | 级别 | 用途 |
|---|---|---|
| `project.read` | 必需 | 读取 sdkconfig / idf_component.yml / CMakeLists.txt（项目类型判定、目标芯片、依赖、外设） |
| `process:bash` | 必需 | 在 WSL2 中执行 idf.py / idf_tools.py（包装脚本先 source export.sh） |
| `storage` | 必需 | 缓存探测到的 IDF_PATH |
| `project.write` | 可选 | 移除依赖时编辑 idf_component.yml；一键添加驱动组件时写 main/CMakeLists.txt |
| `clipboard` | 可选 | 复制骨架 / clangd 配置片段 |

## 使用

1. **文件 › 远程开发…** 打开 WSL2 中的 ESP-IDF 工程（或任意目录）。
2. 打开 **查找操作 → ESP-IDF: Open Dashboard**（快捷键 `Ctrl+Alt+E`），首次会探测 ESP-IDF 环境。
3. 若自动探测失败（提示"环境未找到"）：**设置 › 插件 › ESP-IDF** 中填写 `IDF_PATH` —— 必须是 **WSL2 内的 Linux 绝对路径**（正斜杠、含 `export.sh`），例如 `/home/dev/esp/esp-idf-v5.4.1/esp-idf-v5.4.1`。填 `\\wsl.localhost\...` 这类 Windows UNC 路径或反斜杠路径会被自动转换，但仍建议直接写 Linux 路径。自动探测顺序：设置 → 缓存 → 继承的 `IDF_PATH` → `~/.espressif/idf-env.json` → 常见目录扫描。
4. **串口**：在仪表盘顶部下拉里点选；列表为空说明 WSL2 内没有串口 —— 需在 Windows 侧 `usbipd list` → `usbipd attach --wsl --busid <ID>`，再点「刷新串口」；并确认用户在 `dialout` 组。若顶部显示 `USB 权限未修复`，点「一键修复 USB 烧录环境」：它在 `~/.bashrc` 写入 `alias espfix='sudo chmod 666 /dev/ttyUSB* /dev/ttyACM* 2>/dev/null'` 并立即执行；之后每次烧录前插件都会自动运行同样的修复，终端里也可直接敲 `espfix`。sudo 需要密码时会在终端里提示输入一次；想彻底免密可执行 `sudo usermod -aG dialout $USER` 后重开终端（或为 chmod 配置 NOPASSWD）。
5. **外设开发**：外设速查卡片里点「一键添加 esp_driver_xxx → main/CMakeLists.txt」，直接编译即可；仍报找不到头文件时先 `idf.py reconfigure`。
6. **刷新**：插件已不再后台监听文件变化（去掉了 `files-changed` 事件）。在终端手动改了 `sdkconfig` / 依赖后，点顶部「刷新」或切回该窗口（自动 `resync`）即可重新读取；在设置里改过 `IDF_PATH` 等也会在下次刷新/操作时自动使缓存失效（`sync_settings`）。

## 设置项（设置 › 插件 › ESP-IDF）

| 键 | 默认 | 说明 |
|---|---|---|
| `idfPath` | 空（自动探测） | ESP-IDF 根目录：WSL2 内 Linux 绝对路径（正斜杠，含 `export.sh`） |
| `idfToolsPath` | `~/.espressif` | 工具目录（IDF_TOOLS_PATH） |
| `flashPort` | 空（自动探测） | 串口兜底值（推荐用仪表盘下拉点选，点选结果优先） |
| `flashBaud` | `921600` | 烧录波特率 |
| `defaultTarget` | `esp32` | 新工程/无 sdkconfig 时的预选芯片 |

## 架构要点

所有 `idf.py` 调用走统一原语：`bash -c "<包装脚本>" idf.py …`，包装脚本先 `source $IDF_PATH/export.sh` 再 `exec idf.py "$@"`——解决 SSH exec channel 最小环境与插件"只能新增环境变量"两个限制。长命令（build/flash/esp-clang 安装）流式执行并显示在仪表盘输出抽屉，可用 IDE 后台任务的取消按钮中止；monitor / menuconfig 使用键控终端，交互体验与原生一致。

**项目类型隔离**：所有命令、仪表盘视图、状态栏项都带 `when` 条件（非 ESP-IDF 项目不可见）；`activation` 不含全局事件；`activate` 不做任何全局注册；`src/gate.rs` 的 `ensure_esp_idf_project` 在每个命令 / 仪表盘消息入口做一次轻量内容检测（几次 `exists` + 最多读两个 `CMakeLists.txt`，全程走 `project.read` 能力，不绕过宿主直接读盘）。被拦住时记录一条 warn 日志并返回友好提示。

详见 [DESIGN.md](DESIGN.md)。
