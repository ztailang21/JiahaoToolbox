# 嘉豪工具箱 (JiahaoToolbox) v2.1.0

原生 **Rust (x64)** 编写的 Windows 10/11 轻量单文件系统工具箱，整合**后台效率管理（EcoQoS）**、**游戏模式（内存/显存一键释放与恢复）**与**系统防护/更新控制**，零外部运行时依赖、零桌面残留配置文件。

> 原 C# (.NET Framework 4.8) v1.0.1 版本保留在 Git 标签 `v1.0.1-csharp` 中。

## 核心功能

- **总览**：一屏掌握后台效率监控状态、前台自动豁免状态，以及 Microsoft Defender、Windows 自动更新、智能应用控制与微软商店安装服务状态。
- **效率管理**：
  - 支持从运行中桌面应用选择（启用前预览可信安装目录与受影响进程路径）或手动选择 `.exe` / `.lnk` 快捷方式。
  - 严格安装目录作用域 + 校验创建时间的父子进程树展开，避免误伤其他目录同名进程。
  - 基于 `SetWinEventHook` 的事件驱动前台自动豁免：目标应用切至前台立即精准恢复原优先级与 EcoQoS。
  - 首次修改前保存原始调度状态，取消勾选或「精准还原」仅恢复由本工具修改过的进程。
- **游戏模式**：
  - 实时读取当前运行中用户应用的 **内存（RAM）+ 专用 GPU 显存（VRAM，原生 PDH `Local Usage`）**，按资源占用降序展示。
  - 内置硬件控温（如 GHelper）与网络代理保护白名单，支持「勾选高占用」一键选中并自动记住常用关闭清单。
  - 采用两阶段安全关闭（先发 `WM_CLOSE` 优雅保存退出，超时再清理顽固残留进程），支持退出游戏模式一键重新打开本次关闭的应用、暂停工具箱后台轮询及可选电源计划切换。
- **防护与更新**（按需 UAC 提权，默认普通模式启动以支持免 UAC 静默自启）：
  - **Microsoft Defender**：检测篡改保护（绝不绕过，开启时引导至安全中心）、一键停用/启用 Defender、添加程序目录排除项。
  - **Windows 自动更新**：默认采用「暂停系统更新至 2099 年 + 禁用 `WaaSMedicSvc`/`UsoSvc` 与计划任务」模式，保留 `wuauserv`/`dosvc`/`BITS`/`InstallService` 为手动，确保 **Microsoft Store 正常下载与更新应用**；同时提供显式可选的「彻底禁用底层服务」强力锁死模式（明确标明会影响微软商店），并支持一键启用/全面修复。
  - **智能应用控制（Smart App Control）**：检测状态并支持设为关闭或评估模式（需重启生效）。
  - **一键恢复默认**：一键解锁并修复 Windows 更新服务（含商店）与恢复 Defender 配置。
- **通用设置**：开机静默托盘自启（自动清理旧版 `AutoEcoControl` 自启项）、关闭最小化到托盘、扫描间隔与后台优先级配置、导入旧版配置。

## 构建与验收

需安装 Rust GNU x64 工具链（`stable-x86_64-pc-windows-gnu`，工具链自带 `rust-lld`，无需安装 MSVC 或 MinGW）与 Windows PowerShell 5.1+：

```powershell
cargo test --locked
.\build.ps1
Start-Process -FilePath .\publish\JiahaoToolbox.exe -ArgumentList '--render-pages "target\preview"' -Wait
```

- `build.ps1` 编译 Release（LTO + Strip）并输出到 `publish\JiahaoToolbox.exe`，打印文件大小与 SHA-256。
- `build.rs` 使用纯 Rust 生成标准 AMD64 COFF `.rsrc` 对象，直接嵌入 `app.ico` 与 `app.manifest`（`asInvoker` + `PerMonitorV2`）。
- 命令行参数：`--tray`、`--page=<overview|eco|guard|settings>`、`--resume-eco`、`--wait-pid=<pid>`、`--render-pages <dir>`（只读离屏截图模式，不改配置/不改系统）。

## 配置文件

配置固定存放在 `%APPDATA%\JiahaoToolbox\config.json`（与 v1.0.1 PascalCase JSON 完全兼容），崩溃日志写入同目录 `crash.log`，绝不在桌面或程序目录生成额外文件。

## 源码结构

- `src/main.rs`：命令行解析、单实例互斥体与消息唤醒、Win32 消息循环与 panic 日志。
- `src/window.rs`：主窗口事件、系统托盘、`SetWinEventHook` 前台监听、后台防护工作线程。
- `src/pages.rs`、`src/draw.rs`、`src/dialog.rs`：四页 Fluent UI 声明式布局、GDI+ 双缓冲与 ClearType 文本绘制、原生模态对话框。
- `src/config.rs`：配置读取、v1.0.1/旧版迁移与 `MoveFileExW` 原子保存。
- `src/eco.rs`：EcoQoS 效率引擎、进程树匹配与精准还原。
- `src/game.rs`：游戏模式引擎、原生 PDH GPU 专用显存检测、两阶段安全关闭与应用恢复。
- `src/guard_acl.rs`：`TrustedInstaller` 令牌模拟与抗受限注册表 ACL 锁定/解锁助手。
- `src/guard.rs`：Defender、Windows Update、Smart App Control 检测与控制逻辑。
- `src/win.rs`：Win32 注册表、文件选择、COM `.lnk` 快捷方式解析与开机自启封装。
- `build.rs`：纯 Rust COFF 资源生成脚本（嵌入图标与 manifest）。
