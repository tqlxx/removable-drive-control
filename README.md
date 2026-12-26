# 移动存储控制器 (`removable-drive-control`)

[![CI](https://github.com/tqlxx/removable-drive-control/actions/workflows/ci.yml/badge.svg)](https://github.com/tqlxx/removable-drive-control/actions/workflows/ci.yml)

专为携带移动硬盘/U盘在外部电脑（如网吧、实验室、临时办公机）工作的开发者打造的 **Windows 单文件轻量级桌面 GUI + 系统托盘工具**。

## 核心功能

1. **动态盘符环境变量管理**
   - 自动识别目标移动盘符，支持相对路径与 `${DRIVE}` / `${DRIVE_ROOT}` / `${BASE}` 占位符。
   - 仅修改当前用户级 `HKCU\Environment`，**默认无需管理员权限**，并通过 `WM_SETTINGCHANGE` 广播通知新开的终端/IDE。
   - 每次首次注入前会将原始值快照保存在 `%LOCALAPPDATA%\removable-drive-control\session_<卷序列号>.json`，**不占用移动盘本身**，还原时精准恢复原有变量、仅移除本工具新增的 PATH 条目。

2. **字体一键安装与卸载**
   - 自动扫描配置目录中的 `.ttf` / `.otf` / `.ttc` 字体（例如代码编辑器使用的等宽/连字/Nerd Font）。
   - 安装时将字体复制到 `%LOCALAPPDATA%\Microsoft\Windows\Fonts`，写入当前用户注册表并调用 `AddFontResourceW` + 广播 `WM_FONTCHANGE`。
   - **无需管理员权限**，且 Windows GDI 不会锁定移动盘上的字体原文件。

3. **占用检测与一键无痕安全弹出**
   - 多层扫描占用目标盘的进程：资源管理器浏览窗口、从该盘运行的程序、加载了该盘 DLL 的进程、工作目录在该盘的进程、以及打开了该盘文件的句柄（带超时保护，避免命名管道死锁）。
   - 仅关闭浏览目标盘的资源管理器窗口（绝不杀死 `explorer.exe`）。
   - 遇到高权限进程导致 `AccessDenied` 时，提供「以管理员身份重启」按钮。
   - 当本程序本身就运行在目标移动盘上时，自动复制到 `%TEMP%` 启动独立弹出助手，主程序立即退出释放自身句柄，弹出完毕后弹窗提示并自动删除临时文件。
   - 优先使用 Windows 原生 `CM_Request_Device_EjectW` 安全弹出硬件，失败时回退至 `FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME` / `IOCTL_STORAGE_EJECT_MEDIA`。
   - 默认在弹出前**自动还原环境变量并卸载临时字体**，实现网吧无痕离开。

## 快速使用

1. 将编译得到的 `removable-drive-control.exe` 放到移动硬盘中（例如 `E:\tools\rdc\`）。
2. 在同目录放置 `rdc.toml`（首次启动会自动生成默认模板，也可参考 [rdc.toml.example](rdc.toml.example)）。
3. 将你的字体文件放入 `E:\fonts\`（或在 GUI「字体管理」中添加目录）。
4. 在网吧插上硬盘后双击运行，点击 **「🚀 一键开启工作环境」**。
5. 工作结束点击 **「⏏ 一键解除占用并安全弹出」**，等待提示安全弹出后即可拔出。

## 路径解析规则

- `${DRIVE}` → 当前盘符（例如 `E:`）
- `${DRIVE_ROOT}` → 盘符根目录（例如 `E:\`）
- `${BASE}` → 程序所在目录（例如 `E:\tools\rdc`）
- `\sdk\go` → 始终相对于盘符根目录（`E:\sdk\go`）
- `./fonts` / `../shared` → 始终相对于程序所在目录
- `sdk\go\bin` → 由 `general.resolve_root`（`"drive"` 或 `"exe_dir"`）决定

## 构建与测试

```powershell
cargo test
cargo build --release
```

生成的可执行文件位于 `target\release\removable-drive-control.exe`。
也可以使用诊断模式检查驱动器识别与配置：

```powershell
.\target\release\removable-drive-control.exe --check
```

## CI/CD 与发布

- **CI**（`.github/workflows/ci.yml`）：推送或 PR 至 `main` 时自动在 `windows-latest` 上执行 `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --locked`、`cargo build --release --locked` 与 `--check` 冒烟测试，并上传构建产物（保留 14 天）。
- **Release**（`.github/workflows/release.yml`）：推送形如 `v*` 的标签时自动构建、打包 `.zip` / 独立 `.exe` 并生成 `SHA256SUMS.txt` 发布到 GitHub Releases：

```powershell
git tag v0.1.0
git push origin v0.1.0
```
