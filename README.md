# Flow 应用流量管理（Pure Rust + Tauri v2）

## 快速开始

在项目目录中运行对应脚本。需要 Rust、Cargo 和平台对应的 Tauri v2 编译依赖，Cargo 会获取缺少的构建依赖并用 `release-fast` 编译。

Windows

```powershell
.\start.cmd
```

Linux / macOS

```bash
./start.sh
```

关闭窗口可收至托盘。要结束桌面端，在系统托盘菜单选择「退出 Flow」。脚本也接受[命令行运维参数](#cli-运维模式)。

Linux 已加载 NVIDIA 驱动时，桌面端默认禁用 WebKitGTK 的 DMA-BUF。可用 `WEBKIT_DISABLE_DMABUF_RENDERER=0 ./start.sh` 恢复默认渲染行为。

## 核心能力

Flow 基于 Clash Verge Rev / Mihomo，按应用、域名和 IP/CIDR 选择直连、代理组、具体代理节点或沿用订阅规则。采用 **Rust 进程内后端 + Tauri v2 + 原生 Web UI** 单二进制架构，支持 Windows、Linux、macOS。

- **应用与连接分流**：按进程名称或完整路径指定直连、代理组或具体代理节点，实时查看连接数、流量柱状图与代理链。
- **域名与 IP/CIDR 分流**：支持 `DOMAIN`、`DOMAIN-SUFFIX`、`IP-CIDR`、`IP-CIDR6`；IPv4 无掩码时末位 `.0` 自动补 `/24`，其他地址补 `/32`；直连 IP/CIDR 自动加入 TUN `route-exclude-address`。
- **域名配合 TUN 排除**：直连域名可开启「返回真实 IP」，再为实际使用的目标 IPv4/IPv6 地址添加直连规则。域名的解析地址变化后需更新对应的 IP 规则。目标 IP 的其他连接也会走地址排除。Fake-IP 黑名单和规则模式支持自动添加例外。
- **域名自动绕过 TUN**：直连域名可开启「自动绕过 TUN」。Flow 解析所填域名的 A 和 AAAA 记录，为有效地址维护 `/32` 和 `/128` 排除，并在 DNS 结果变化时更新。地址由系统路由选择出口。不同域名共用地址时也会受排除影响。子域名须单独填写，Fake-IP 白名单模式暂不支持此功能。
- **RustDesk 自动绕过 TUN**：解析 RustDesk 日志与配置中的远端公网 IP，自动维护 TUN 路由排除，流量直接走物理网卡。
- **WebDAV 规则同步**：支持强 ETag 乐观并发、冲突检测、缺失代理组映射、下载前自动备份与定时自动上传。
- **系统托盘与无管理员后台服务**：关闭窗口可最小化至托盘；开启后台常驻后通过单二进制 `--service` 模式自启并持续维护规则（Windows 登录启动项 / Linux systemd 用户服务 / macOS LaunchAgent）。
- **在线检查更新**：接入公共 `shared/toolbox-updater`，顶部栏支持检查更新、SHA-256 校验下载与一键安装升级。

## 构建与发布

- 编译 Release 二进制：
  ```bash
  cargo build --release --manifest-path src-tauri/Cargo.toml
  ```
- 编译平台安装包（Tauri v2）：
  ```bash
  npm run build
  ```
- 使用工作区根目录统一发布工作台进行版本号管理、编译与上传服务器：
  ```cmd
  ..\publish-gui.cmd
  ..\publish.cmd app-traffic-manager
  ```

## CLI 运维模式

单二进制 `flow-traffic-manager` 同时内置以下无界面命令：

- `--init [--clash-dir <路径>] [--data-dir <路径>]`：初始化本机配置
- `--once`：执行一次日志扫描与规则应用
- `--service [--data-dir <路径>]`：无界面后台常驻规则服务
- `--doctor`：输出 Clash API 连通性与环境诊断 JSON
- `--network-check`：在 Windows 输出本机 IP、当前和永久默认路由及主备出口建议 JSON
- 「网络出口 → 路局路由预设」可编辑网关、目标网段和跃点。在 Windows 点击「一键设置」并确认管理员授权后写入永久路由。其他系统可复制命令。
- `--uninstall`：移除本工具注入的规则、TUN 路由排除和 Fake-IP 例外

macOS 安装包使用 ad-hoc 签名，构建流程会验证应用签名。正式签名与公证需要另行配置 Apple Developer ID。

## 代码结构

- `src-tauri/src/main.rs`：Tauri v2 桌面入口、系统托盘、单实例锁与 CLI / 后台服务入口
- `src-tauri/src/runtime_paths.rs`：跨平台数据目录、Clash Verge 与 RustDesk 路径解析
- `src-tauri/src/bypass.rs`：Clash Verge `Script.js` / `clash-verge.yaml` 维护、RustDesk 日志解析与 Clash API 通信
- `src-tauri/src/policies.rs`：应用、域名（IDNA）与 IPv4/IPv6 CIDR 规则校验
- `src-tauri/src/webdav_sync.rs`：WebDAV 规则快照同步引擎
- `src-tauri/src/background_service.rs`：跨平台用户级后台常驻注册
- `src-tauri/src/icons.rs`：本机应用图标提取与缓存
- `src-tauri/src/server.rs`：本机回环 HTTP 管理服务与在线更新接口
- `shared/toolbox-network`：公共本机网络检查库。Flow 的「网络出口」页可检查路由并复制主备配置 JSON。
- `ui/index.html`：零构建原生管理界面（编译期嵌入二进制）
