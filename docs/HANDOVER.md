# Codex Context Hub 开发交接

## 1. 项目目标

Codex Context Hub 是 Windows 桌面版 Codex 的状态条扩展。程序用 Rust 和 Win32 原生界面实现，读取 Codex 本地会话、当前模型信息和 DeepSeek 官方余额接口；不修改 Codex，也不要求用特殊方式启动 Codex。

产品约束：

1. 状态条贴近模型选择器，不遮挡模型选择器、上下文圆环、计划模式按钮、输入法、预览或文档阅读内容。
2. 只监控 DeepSeek 账户余额，不计算“本对话费用”。
3. 状态条不进入 Alt+Tab、任务栏或 Win+Tab；设置窗口是普通顶层窗口。
4. 不注册系统服务，不要求管理员权限。
5. 不读取或保存提示词、回复正文、工具输出、API 密钥和真实余额日志。
6. 常驻程序不加载 .NET、WPF、WinForms、WebView 或 Electron。

## 2. 仓库结构

```text
Cargo.toml / Cargo.lock   应用包定义与依赖锁定
build.rs                  编译并链接 Windows 图标和版本资源
src/main.rs               窗口、绘制、会话统计、余额、托盘与设置
src/uia.rs                UI Automation 定位、工作面识别和安全计算
src/update.rs             版本比较、Release 解析、SHA-256 与更新状态
assets/app.rc             EXE 图标及版本信息
assets/icon.ico           多尺寸应用图标
assets/icon.png           PNG 预览
assets/material-symbols-data-usage-rounded.svg  原始图标路径
docs/HANDOVER.md          本交接文档
```

`target/`、可执行文件和本机缓存不提交到仓库。

## 3. 应用身份

- 产品名和窗口名：**Codex Context Hub**。
- Cargo 包名与主程序：`codex-context-hub`。
- 版本：`1.1.1`。
- 主窗口类：`CodexContextHub`。
- 设置窗口类：`CodexContextHubSettings`。
- 当前离线自启动值：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\CodexContextHub`。

`build.rs` 调用 `windres.exe` 把 `assets/app.rc` 编译为 COFF 资源对象并链接进 EXE。资源包含图标 ID `1` 与 `VERSIONINFO`。`main.rs` 通过 `LoadIconW` 读取资源 ID `1`，统一用于主窗口、设置窗口和托盘。

## 4. 状态条

### 4.1 外观与布局

- 状态条使用 `WS_EX_LAYERED`、`WS_EX_TOOLWINDOW`、`WS_EX_NOACTIVATE` 和置顶样式；必须调用 `SetLayeredWindowAttributes`，否则分层窗口不可见。
- 状态条底色会从 composer 内多个安全位置读取屏幕背景像素并取出现次数最多的颜色，因此浅色模式保持白色，深色模式与 Codex 输入区底色一致；主题变化后约 1 秒内重新采样。文字颜色根据背景亮度切换，不保存截图、文字或像素数据。
- GDI 绘制文字，不使用描边、透明边缘或阴影。
- 字体基于系统默认控件高度生成 Segoe UI，与模型选择器字号一致。
- 最大窗口宽度为 336 DIP。在模型选择器左侧时文字右对齐；在右侧时文字左对齐。
- 每帧按可用宽度选择：
  1. `轮次/步骤 · 总 token · 缓存 · 余额`
  2. `总 token · 缓存 · 余额`
  3. `缓存 · 余额`

当前 150% DPI 实测：可用文本宽度 480 px，完整文本 411 px，因此正常宽窗口选择完整布局。

### 4.2 托盘与设置

- 主窗口创建后调用 `Shell_NotifyIconW` 添加托盘图标；退出时删除。
- 托盘左键单击或双击打开设置，右键菜单包含“设置…”和“退出”。
- 设置窗口提供“登录 Windows 时自动启动”自绘开关与“保存/取消”按钮；开关显式维护选中状态，点击后立即重绘。
- 保存时使用 `RegSetKeyValueW` 写入当前用户 Run 项，值为带引号的当前可执行文件路径；取消勾选时使用 `RegDeleteKeyValueW` 删除。
- 应用不会自行勾选或修改启动项；只有用户点击“保存”才写入。
- 设置窗口使用 GDI 自绘的 Codex 风格浅色/深色配色、圆角卡片、自定义开关和按钮，保留原生 BUTTON 的键盘操作。
- 左下角显示当前 Cargo 版本；有新 Release 时绘制红色 `NEW` 角标。点击版本区域打开更新窗口，使用只读 RichEdit 显示双语 Release Notes。

## 5. 定位与工作面

### 5.1 UIA 基础定位

`src/uia.rs` 在进程启动早期调用 `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`。定位步骤：

1. 通过进程路径识别 Codex 顶层窗口。
2. 按空格分词匹配 `ProseMirror` 编辑框，并向上查找 `ComposerLayoutBody-*`。
3. 在 composer 子树内查找模型选择器，支持类名或当前模型名提示。
4. 查找模型选择器左侧的小型 ProgressBar 作为上下文圆环。
5. 收集同栏交互控件矩形，作为状态条不可覆盖区域。

`--probe <文件> [模型名]` 输出窗口、composer、模型选择器、圆环、工作面、阅读区域数量、最终矩形和原因。

### 5.2 工作面状态

`Surface` 分离为 `Chat`、`Document`、`Unknown`：

- 选中文件标签、焦点位于阅读容器，或检测到足够大的文档/预览/代码面板时进入 `Document` 并隐藏。
- 输入框自身及其 UIA 后代始终归入 composer，不会因多行文字撑高编辑区而被识别为文档或预览面板。
- 输入法候选或临时查询失败保留最多 2.5 秒最后有效位置。
- 明确识别文档或 composer 真正消失时清除最后位置。
- 最终候选矩形必须位于窗口和 composer 内，不得与模型选择器、圆环、交互控件或阅读区域相交。
- `ElementFromPoint` 对候选矩形多个水平位置做校验；命中节点必须属于 composer 或确实包含 composer。

### 5.3 事件与缓存

- UIA 查询集中在单个长期 MTA 线程。
- 使用 `SetWinEventHook` 监听前台、焦点、控件创建/销毁/显隐、拖动与最小化事件。回调只设置唤醒句柄并递增代际编号，不执行 UIA 查询；高频 `EVENT_OBJECT_LOCATIONCHANGE` 不注册，避免光标和流式动画触发整树扫描。
- 连续事件按 80 毫秒合并；查询期间继续出现新事件时安排重扫，并按 250 毫秒、500 毫秒……最高 2 秒自适应退避，避免事件风暴导致 UIA 持续占满 CPU。
- 成功定位后缓存 composer、模型选择器、圆环、交互控件和阅读区域引用；普通移动只刷新边界。
- 无事件时仅在 Codex 前台且未最小化时做 2 秒低频兜底。
- 曾直接注册 UIA COM 结构和焦点处理器，实测线程和句柄显著增加，因此已改为 WinEvent 唤醒方案。

`--diagnose-uia <文件> [模型名]` 输出匿名节点编号、父子编号、深度、控制类型、白名单结构标记、矩形、离屏和选中状态。它不输出元素名称、AutomationId、正文或文件名。

## 6. 会话统计

`main.rs` 从 `%CODEX_HOME%\sessions\**\*.jsonl` 建立轻量索引：

1. 动态读取 `winsqlite3.dll`，以只读方式查询 `%CODEX_HOME%\.codex-global-state.sqlite`；先读取 `electron-renderer-content-owner` 当前作用域，再读取该作用域的 `desktop-last-route-v1`，解析 `/local/<thread-id>`。
2. 每个 rollout 文件只读取首行 `session_meta`，取得线程 ID 与父线程 ID，找到活动线程对应的根会话，并沿 `parent_thread_id` 收集子代理；只有活动路由不可用时才回退到最近修改的根会话。
3. 根会话按唯一 `turn_id` 统计轮次。
4. `function_call`、`custom_tool_call`、`local_shell_call`、`web_search_call`、`mcp_tool_call`、`computer_use_call`、`tool_search_call` 按调用 ID 统计步骤。
5. `token_usage_record` 按 `response_id` 去重，累计输入、缓存输入和输出；输出已经包含推理 token。
6. 文件缺少逐响应记录时，回退到最新 `total_token_usage`，其次使用最新 `last_token_usage`。
7. 总 token 为累计输入加输出；缓存比例为缓存输入除以全部输入。

rollout 解析使用进程内增量缓存：记录每个文件已消费的字节偏移、响应 ID、工具 ID、轮次 ID 与累计值，只读取文件新追加的完整行；文件截断时自动重置。线程/父子索引也按路径和修改时间缓存，避免每 2 秒重复读取所有文件首行。

会话统计每 2 秒刷新一次，余额每 60 秒刷新一次。切换 Codex 对话后无需切换窗口，通常 2 秒内会切换到新会话的总量；同一会话只累计该根线程及其子代理，不跨对话共享。

`--usage-check <文件>` 只写轮次、步骤、token 和缓存输入计数。
`--active-thread-check <文件>` 只写 `active_route=yes/no` 与 `root_found=yes/no`，不输出线程 ID。

## 7. DeepSeek 余额

- 读取 `%CODEX_HOME%\config.toml`。
- 查找顶层 `model_provider`，只使用对应 `[model_providers.*]` 的凭据。
- 凭据优先使用 `experimental_bearer_token`，否则读取 `env_key` 指向的环境变量。
- 只有当前提供方名称包含 `deepseek` 或 `base_url` 包含 `api.deepseek.com` 时才查询余额。
- 使用 WinHTTP：`WINHTTP_FLAG_SECURE_DEFAULTS`、`WINHTTP_FLAG_SECURE` 和超时设置。
- 解析 `balance_infos`，优先显示 CNY，否则显示第一个币种；金额来自官方响应，不做汇率换算。
- 凭据只存在内存中，不写日志、设置或诊断输出。

`--balance-check <文件>` 只输出 `status=ok` 或失败类别，不输出金额。

## 8. 自动更新

- 每次启动后台查询公开接口 `https://api.github.com/repos/zzygentleman/Codex-Context-Hub/releases/latest`；携带当前应用 User-Agent，不携带账户凭据。
- 只接受版本号高于当前 `env!("CARGO_PKG_VERSION")` 的正式 Release。草稿、预发布、相同或更旧版本均不显示更新。
- 从 Release 附件中严格匹配 `CodexContextHub-vX.Y.Z.exe` 与 `CodexContextHub-vX.Y.Z-sha256.txt`，使用 GitHub API 的 Release Asset 地址下载并显式跟随最多 5 次 GitHub 重定向。
- WinHTTP 以 16 KiB 分块写入 `%LOCALAPPDATA%\CodexContextHub\updates\*.part`，按下载字节数与附件大小更新百分比；关闭更新窗口或取消会终止下载并删除未完成文件。
- 下载完成后核对文件大小，使用 Windows CNG `BCryptHash` 计算 SHA-256，并与校验文件中精确匹配的 EXE 条目比较。校验失败时保留旧应用并显示原因。
- 校验成功后把当前 EXE 复制到 `%TEMP%\CodexContextHub-updater-<pid>.exe`，以内部 `--apply-update` 模式启动。助手等待旧进程退出，复制新文件到目标目录的同级临时文件，通过 `ReplaceFileW` 原子覆盖目标并重新启动。
- 替换失败时助手写回错误信息并重新启动旧版本；新版本启动后读取一次错误信息并在更新窗口提供重试。
- 新版本启动约 2 秒后清理更新助手和残留 `.part` 文件。启动项继续指向原 EXE 路径，无须修改注册表。
- 更新不请求 UAC。目标目录必须对当前用户可写；只读目录会在更新窗口中明确失败。

## 9. 构建与测试

当前构建机工具链：

| 组件 | 路径 | 说明 |
| --- | --- | --- |
| Rustup / Rust | `C:\Users\65792\.rustup` | GNU 目标，Rust 1.100.1 |
| Cargo | `C:\Users\65792\.cargo` | crate 缓存与命令 |
| MinGW-w64 | `C:\ProgramData\mingw64` | GCC、binutils、`windres.exe` |

构建：

```powershell
cargo test --offline
cargo build --release --offline
```

如果当前进程的 `PATH` 未包含 MinGW，可设置：

```powershell
$env:WINDRES='C:\ProgramData\mingw64\bin\windres.exe'
```

`build.rs` 优先读取 `WINDRES`，其次尝试 `PATH` 中的 `windres`，最后尝试 `%ProgramData%\mingw64\bin\windres.exe`。

当前 29 项测试覆盖：

- 左右贴靠、圆环边界和安全控件避让；
- 文档工作面优先隐藏、阅读矩形强制换侧或隐藏；
- 计划模式、预览移动、未知状态和命中资格；
- 模型提示词和匿名诊断字段清理；
- 当前提供方凭据隔离、余额币种格式和启动命令引号；
- 轮次/步骤/token 去重、token-count 回退与三档文本格式。
- Codex 当前账户作用域和 `/local/<thread-id>` 活动路由解析。
- rollout 增量偏移读取，确认已有行不会重复计数。
- 深浅背景主色选择、文字对比色以及安全取色位置生成。
- 版本解析与比较、Release JSON、附件精确匹配、SHA-256、进度边界和原子文件替换。

## 10. 真实环境验证

已确认：

- Codex 26.1218、150% DPI、`1940×1250` 聊天窗口可定位 composer 与模型选择器。
- 状态条与模型选择器使用同字号时，完整布局仍优先显示。
- DeepSeek 官方余额接口可成功返回；检查过程不输出真实金额。
- 托盘菜单可以打开设置窗口；设置窗口可进入 Alt+Tab/任务栏。
- 自启动开关可写入当前用户 Run 项、指向当前 EXE，取消后正确删除。
- 活动路由检查在当前 Codex 返回 `active_route=yes`、`root_found=yes`。
- GitHub `/releases/latest` 查询和 Release Notes 窗口已验证。
- 真实 v1.0.2 Release 附件通过 API Asset 重定向下载成功，文件大小与 SHA-256 校验成功（`download=ok`、`checksum=ok`）。
- 文档和图片查看时状态条能够响应工作面变化；Codex 改版后仍需重新执行真实桌面回归。

## 11. 已知限制

- 尚无官方 API 单价列表或手动价格刷新 UI。
- 会话选择依赖 Codex `.codex-global-state.sqlite` 的当前渲染作用域和活动路由；Codex 修改这些内部键后需要重新适配，失败时会回退到最近修改的根会话。
- 尚无正式安装器、卸载项或开始菜单快捷方式。
- 自动更新只支持当前用户可写的 EXE 目录；如果应用位于 Program Files 等只读位置，会提示替换失败而不会请求管理员权限。
- 文件面板识别依赖当前 Codex 的 UIA 结构和焦点树，Codex 改版后必须用匿名诊断重新确认。
- 托盘图标使用系统通知区域；被 Windows 折叠到隐藏图标区时需要从 `^` 展开。

建议下一阶段依次完成：官方价格只读页面与缓存、安装/卸载器、更多真实桌面回归。

## 12. 隐私与排错红线

- 不记录、不提交 DeepSeek API 密钥、余额金额或会话正文。
- 诊断命令只输出匿名结构、矩形和数值计数。
- 不提交 `target/`、EXE、工具链、本机 settings 或日志。
- 状态条不显示：检查 `SetLayeredWindowAttributes`、anchor 查询、工作面是否为 `Chat`、候选矩形是否命中 composer。
- 开机未启动：检查 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\CodexContextHub` 是否指向当前 EXE。
- 图标未更新：确认 `build.rs` 成功调用 `windres.exe`，且资源 ID `1` 已链接进 EXE。
