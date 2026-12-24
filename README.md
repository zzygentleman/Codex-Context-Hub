<p align="center">
  <img src="assets/icon.png" width="112" height="112" alt="Codex Context Hub icon">
</p>

<h1 align="center">Codex Context Hub</h1>

<p align="center">
  A lightweight Rust/Win32 status bar for Codex Desktop
</p>

<p align="center">
  <a href="https://github.com/zzygentleman/Codex-Context-Hub/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/zzygentleman/Codex-Context-Hub?style=flat-square"></a>
  <img alt="Windows 10/11 x64" src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4?style=flat-square">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-Win32-000000?style=flat-square&logo=rust">
  <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/github/license/zzygentleman/Codex-Context-Hub?style=flat-square"></a>
</p>

Codex Context Hub 将当前会话统计、DeepSeek 余额和更新入口放在 Codex 模型选择器旁，不修改 Codex，也不需要用特殊方式启动 Codex。

## 功能

- **当前会话统计**：显示当前 Codex 对话及其子代理的轮次、工具步骤、累计 token 和缓存比例，不混入其他对话。
- **DeepSeek 余额**：仅在当前模型使用直连 DeepSeek API 时读取官方余额接口；切换到其他提供方时隐藏。
- **自动主题匹配**：读取 Codex 输入区的实际背景色，浅色保持白色，深色与输入区同色且无可见边框、阴影或分层。
- **安全定位**：优先贴近模型选择器；在文档、文件预览或阅读面板出现时隐藏，不覆盖输入控件、上下文圆环或阅读内容。
- **轻量常驻**：使用 Rust、Win32、GDI 和系统 WinHTTP，不包含 .NET、WPF、WinForms、WebView 或 Electron 运行时。
- **原生托盘与设置**：托盘左键打开设置，右键提供“设置…”和“退出”；设置中可以开启当前用户的登录自启动。
- **自动更新**：启动时检查 GitHub 最新正式 Release；有更高版本时显示红色 `NEW` 角标，可查看双语 Release Notes、下载进度和错误状态。更新会校验 SHA-256，原子替换当前 EXE 并自动重启。
- **Alt+Tab 排除**：状态条使用工具窗口且不激活，不出现在 Alt+Tab、任务栏或 Win+Tab；设置和更新窗口仍作为普通窗口工作。

## 界面

<p align="center">
  <img src="assets/screenshots/interface-dark.png" width="900" alt="Codex Context Hub 界面（深色主题）">
  <br>
  <img src="assets/screenshots/interface-light.png" width="900" alt="Codex Context Hub 界面（浅色主题）">
</p>

## 下载

前往 [GitHub Releases](https://github.com/zzygentleman/Codex-Context-Hub/releases/latest) 下载最新版本：

- `CodexContextHub-vX.Y.Z.exe`：单文件便携程序
- `CodexContextHub-vX.Y.Z-win-x64.zip`：包含程序、README 和许可文件
- `CodexContextHub-vX.Y.Z-sha256.txt`：发布文件 SHA-256 校验值

应用不需要管理员权限，也不需要安装 Rust、MinGW 或 .NET。首次运行后可以从系统托盘打开设置。

自动更新需要当前用户对应用所在目录有写权限。如果 EXE 位于只读位置，更新窗口会保留旧版本并显示替换失败原因。

## 构建

需要 Windows、Rust GNU 工具链和带 `windres.exe` 的 MinGW-w64。`windres` 可位于 `PATH`，也可以通过 `WINDRES` 指定。

```powershell
cargo test --offline
cargo build --release --offline
```

输出位于 `target/release/codex-context-hub.exe`。`build.rs` 会编译 `assets/app.rc`，把图标、产品名称和版本信息嵌入可执行文件。

## 诊断

```powershell
./target/release/codex-context-hub.exe --probe probe.txt
./target/release/codex-context-hub.exe --diagnose-uia diagnostic.txt
./target/release/codex-context-hub.exe --balance-check balance-check.txt
./target/release/codex-context-hub.exe --usage-check usage-check.txt
./target/release/codex-context-hub.exe --active-thread-check active-thread-check.txt
./target/release/codex-context-hub.exe --update-asset-check update-asset-check.txt
./target/release/codex-context-hub.exe --layout-check layout-check.txt
```

诊断结果只包含匿名控件结构、矩形、数值计数、状态或布局宽度，不输出会话正文、文件名、API 密钥、DeepSeek 余额金额或截图。

## 隐私

- 不修改 Codex，不读取或上传提示词、回复正文和工具输出。
- 不把 API 密钥、余额或账单数据写入日志和设置文件。
- 更新查询只访问公开 GitHub Release，不携带用户凭据；下载后使用 SHA-256 校验。
- 主题适配只读取输入区少量背景颜色值，不保存屏幕截图。

更详细的架构、验证结果与已知限制见 [`docs/HANDOVER.md`](docs/HANDOVER.md)。

## 许可

项目代码使用根目录 `LICENSE` 中的 MIT 许可。Material Symbols Data Usage 图标由 Google LLC 提供，使用 Apache License 2.0；详见 `THIRD_PARTY_NOTICES.md` 与 `THIRD_PARTY_LICENSES/Apache-2.0.txt`。
