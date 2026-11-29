# AGENTS.md — app-traffic-manager（Flow 应用流量管理）

本文件用于规范协作开发、逐项变更记录、版本迭代及打包发布流程，遵循工作区根目录 `../AGENTS.md` 统一架构规范。

## 1. 架构说明（纯 Rust + Tauri v2）

本项目已统一为 **100% 纯 Rust 进程内后端 + Tauri v2** 架构，不再依赖 Python 或 PyInstaller sidecar：
- `src-tauri/src/runtime_paths.rs`：跨平台数据目录、Clash Verge 目录与 RustDesk 日志路径解析
- `src-tauri/src/bypass.rs`：RustDesk 远端 IP 学习、Clash Verge `Script.js` / `clash-verge.yaml` 原子写入与 Clash API（HTTP / Unix Socket）通信
- `src-tauri/src/policies.rs`：应用进程、域名（IDNA）与 IPv4/IPv6 CIDR 规则校验
- `src-tauri/src/webdav_sync.rs`：WebDAV 规则快照同步（强 ETag 乐观并发、冲突检测、代理组映射与定时自动上传）
- `src-tauri/src/background_service.rs`：跨平台无管理员权限后台常驻服务注册（Windows 登录项 / Linux systemd 用户服务 / macOS LaunchAgent）
- `src-tauri/src/server.rs`：内嵌本机回环 HTTP 管理接口与共享 `toolbox-updater` 在线更新接口
- `ui/index.html`：零构建原生 Web 管理界面（编译期嵌入二进制）

## 2. 逐项记录与版本发布说明规范（强制）

**每调整一个项点（新增功能、分流/TUN 路由逻辑调整、托盘/后台服务变更、界面交互优化、缺陷修复等），都必须立即写入当前版本的更新说明中；在版本发布时，统一汇总并提交该版本周期内累积的全部更新说明。**

### 开发阶段（每项改动即时记录）
1. 每次完成一个需求或问题修复后，**在提交或结束本次任务前**，必须立即向 `docs/releases/UNRELEASED.md` 对应分组追加一条简洁、面向使用者的变更记录（如版本已提前递增并存在 `docs/releases/V<当前版本>.md`，则直接追加到该文件）。
2. 禁止等到发版时再事后凭记忆补写，禁止遗漏已修改的功能点或修复项。

### 发版阶段（汇总归档、版本同步与提交）
1. **同步全部版本文件**（遵循 SemVer `X.Y.Z`）：
   - `package.json`（`version`）
   - `src-tauri/tauri.conf.json`（`version`）
   - `src-tauri/Cargo.toml`（`[package].version`）
   > 可直接使用工作区根目录发布器 `..\publish-gui.cmd` 或 `..\publish.cmd app-traffic-manager --bump patch` 自动同步上述三个版本文件。
2. **归档并提交全部累积更新说明**：
   - 将 `docs/releases/UNRELEASED.md` 中累积的全部更新项归档为 `docs/releases/V<版本号>.md`，重置 `UNRELEASED.md` 为空白模板，并与版本变更一并提交 Git。

## 3. 常用命令

- 启动桌面应用（纯 Rust，无需 Python）：`.\start.cmd`（Windows）/ `./start.sh`（Linux / macOS）
- 编译检查：`cargo check --manifest-path src-tauri/Cargo.toml`
- 无界面后台服务模式：`flow-traffic-manager --service`（另支持 `--init` / `--once` / `--doctor` / `--uninstall`）
- 统一发布工具（位于工作区根目录）：
  - 图形界面：`..\publish-gui.cmd`（Windows）/ `../publish-gui.sh`（Linux / macOS）
  - 命令行：`..\publish.cmd app-traffic-manager`（支持 `--bump patch|minor|major`、`--skip-build`、`--dry-run`）
- 线上更新地址：`https://64.81.112.231:9443/app-traffic-manager/latest.json`

## 4. 提交与安全注意事项

- **单元测试代码不留在项目中**：不在项目目录或 Rust 源码中保留单元测试文件与 `#[cfg(test)]` 测试模块；验证请通过临时脚本执行后立即清理。
- 严禁提交代理配置、WebDAV 账号密码或二进制构建产物（如 `src-tauri/target/`、`node_modules/`、`dist/`）。
- 修改规则引擎、同步或更新逻辑后，提交前必须执行 `cargo check --manifest-path src-tauri/Cargo.toml` 验证编译通过。
