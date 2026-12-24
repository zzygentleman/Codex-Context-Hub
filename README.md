# Codex Context Hub

Codex Desktop 的状态条扩展，使用 Rust 与 Win32 原生实现。程序贴合 Codex 模型选择器显示会话与 DeepSeek 状态，不修改 Codex，也不需要特殊方式启动。

## 功能

- 可用空间充足时显示轮次、工具步骤、总 token、缓存比例和 DeepSeek 余额；空间不足时依次收缩为 `总 token · 缓存 · 余额` 与 `缓存 · 余额`。
- 会话指标只统计 Codex 当前活动对话及其子代理，切换对话后约 2 秒内刷新，不混入其他会话的数据。
- 与 Codex 模型选择器使用相同字号的 Segoe UI 字体，位于左侧时文字右对齐。
- 自动读取 Codex 输入区的实际背景色：浅色模式保持白色，深色模式与对话输入区同色，无可见分层。
- 识别聊天、文档和未知工作面；文档或预览区域可见时隐藏，候选窗口矩形不得与阅读区域或交互控件相交。
- 纯白无边框、工具窗口和不激活置顶，不出现在 Alt+Tab、任务栏或 Win+Tab。
- 原生托盘图标；左键单击或双击打开设置，右键菜单提供“设置…”和“退出”。
- 设置窗口提供“登录 Windows 时自动启动”，只写入当前用户的 `CodexContextHub` 启动项，不需要管理员权限。
- 设置页采用 Codex 风格自绘界面，左下角显示版本号；GitHub 存在新版本时显示红色 `NEW` 角标和更新说明。
- 更新下载到当前用户目录，使用 Windows CNG 校验 SHA-256 后通过原生临时助手原子替换并重启当前 EXE。
- DeepSeek 余额从官方 `GET https://api.deepseek.com/user/balance` 读取。程序只在内存中使用当前提供方对应的凭据，不把密钥或余额写入日志。
- 应用与托盘图标使用 Material Symbols Data Usage 图形，版权与许可见 `THIRD_PARTY_NOTICES.md`。

## 构建

需要 Windows、Rust GNU 工具链和带 `windres.exe` 的 MinGW-w64。`windres` 应在 `PATH` 中，也可以由 `WINDRES` 环境变量指定。

```powershell
cargo test --offline
cargo build --release --offline
```

输出位于 `target/release/codex-context-hub.exe`。`build.rs` 会编译 `assets/app.rc`，把 `assets/icon.ico` 及应用版本信息嵌入可执行文件。

## 诊断命令

```powershell
./target/release/codex-context-hub.exe --probe probe.txt
./target/release/codex-context-hub.exe --diagnose-uia diagnostic.txt
./target/release/codex-context-hub.exe --balance-check balance-check.txt
./target/release/codex-context-hub.exe --usage-check usage-check.txt
./target/release/codex-context-hub.exe --active-thread-check active-thread-check.txt
./target/release/codex-context-hub.exe --update-asset-check update-asset-check.txt
./target/release/codex-context-hub.exe --layout-check layout-check.txt
```

诊断输出只包含匿名控件结构、矩形、数量、状态或布局宽度，不写会话正文、文件名、API 密钥或真实余额。

架构、验证结果、已知限制和后续开发说明见 [`docs/HANDOVER.md`](docs/HANDOVER.md)。

## 许可

项目代码使用根目录 `LICENSE` 中的 MIT 许可。Material Symbols 图标使用 Apache License 2.0，详见 `THIRD_PARTY_NOTICES.md` 与 `THIRD_PARTY_LICENSES/Apache-2.0.txt`。
