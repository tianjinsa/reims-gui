# Reims vGPU GUI (`reims-gui`)

基于 **Rust + [CPUI](https://github.com/DEEIX-AI/cpui)** 开发的 Windows 原生桌面控制台与系统托盘管理工具，用于全流程管理 [`reims-vgpu`](https://github.com/steelbrain/reims-vgpu) macOS 虚拟机。

纯 CPU 矢量渲染、单可执行文件（约 5 MB）、零 WebView/Electron 依赖，开箱即用。

## 核心特性

### 1. `reims-vgpu` 内核在线下载与多版本管理
- 自动拉取 [`steelbrain/reims-vgpu`](https://github.com/steelbrain/reims-vgpu/releases) GitHub Releases 的 Windows x86_64 预编译包（支持正式版 / Nightly 切换、可选 GitHub 加速前缀）。
- 支持 `curl.exe` 断点续传、实时进度条与速度显示、下载后自动解压清理并一键切换激活版本，同步维护 `reims-ctl.cmd`。
- 支持扫描本地已安装的多版本目录，随时一键回退或安全删除旧版。

### 2. 虚拟机全生命周期管理（创建 / 控制 / 快照 / 删除）
- **新建虚拟机（由用户自备 macOS 镜像）**：
  - 支持从安装/恢复镜像（`.dmg` / `.img` / `.iso`）创建全新虚拟机并自定义 qcow2 磁盘大小与安装器语言（`prev-lang`）；
  - 支持从已有虚拟磁盘（`.qcow2` / `.raw` / `.vmdk` / `.vdi` / `.vhd`）导入（支持复制转换或 `in-place` 原地使用，可选自定义 OpenCore 镜像）；
  - 一键预置 SSH / VNC / SMB / LocalSend 端口转发及窗口拖放环境变量。
- **电源与配置控制**：启动、无头启动、温和关机、完全重启（重载配置）、强制断电（二次确认）、弹出安装镜像（`eject`）、实时修改 vCPU / 内存 / 分辨率 / Vulkan GPU / 音频 / 网络与端口转发。
- **qcow2 快照管理**：秒级创建、恢复与删除系统还原点。
- **安全删除虚拟机**：支持「彻底删除目录与磁盘」或「保留文件（`--keep-files`）」，并自动处理运行中虚拟机的停止与危险操作二次确认。

### 3. Windows 系统托盘与单实例后台驻留
- 任务栏托盘图标带实时绿点运行状态指示，左键显示/隐藏主窗口，右键菜单支持快速启停、重启、网络开关、局域网访问开关、WebDAV/拖放开关、打开 SSH 与切换虚拟机。
- 支持「关闭主窗口时最小化到托盘」、Windows 原生 Toast 通知、单实例防多开，以及 `--tray` 静默启动参数。

### 4. 三合一宿主机 ⇄ 虚拟机文件传输与共享中心
- **方案一 · 共享文件夹（正/反向明确区分）**：
  - **正向共享 (`Windows → macOS`) · 方式 A（内置 WebDAV，推荐）**：程序原生实现 RFC 4918 WebDAV 服务（免管理员权限，支持「仅本机与虚拟机」/「允许局域网访问」独立开关），在 macOS 访达按 `⌘K` 挂载 `http://10.0.2.2:18080/` 即可免密双向读写。
  - **正向共享 (`Windows → macOS`) · 方式 B（Windows 原生 SMB 管理）**：支持在界面中选目录并通过 UAC 提权创建/删除 Windows 原生 SMB 共享，适合大文件满速传输。
  - **反向共享 (`macOS → Windows`)**：提供 SFTP 全盘访问（`sftp://user@127.0.0.2:22`）及 macOS SMB 转发（`127.0.0.1:1445 → 445`）快捷入口。
- **方案二 · LocalSend 互传（软件内置完整指南）**：自动配置 `53318 → 53317` 端口转发（不与宿主机 LocalSend 冲突），界面内置三向地址一键复制、收藏夹配置步骤与防火墙一键放行。
- **方案三 · 窗口直接拖放上传（Host-Drop → SCP 桥接）**：内置监听 `REIMS_VGPU_WINDOW_HOST_DROP_URL`，拖放文件到 macOS 虚拟机窗口后自动通过免密 SCP 传至 macOS 桌面（或自定义目录），并支持一键生成与部署 ED25519 免密密钥。

### 5. SSH 22 端口 + 局域网独立开关 + 实时日志
- 支持 `tcp:0.0.0.0:22-:22`（免填 `-p` 参数直连 `127.0.0.2` / `127.0.0.1` 及局域网 IP）与 `127.0.0.1` 仅本机模式一键切换。
- 内置 `qemu.log`、`serial.log`、控制台操作记录与 `reims-ctl doctor` 宿主机环境诊断。

## 环境与编译

### 运行环境要求
- Windows 10 / 11 x86_64
- 开启 Windows Hypervisor Platform (WHPX) 与支持 Vulkan 的显卡驱动
- Windows 自带 `curl.exe`、`tar.exe`、`ssh.exe`、`scp.exe`（Windows 10/11 默认内置）

### 从源码编译

```powershell
# 克隆仓库
git clone https://github.com/tianjinsa/reims-gui.git
cd reims-gui

# 运行测试（含内置 WebDAV 读写测试与全页面离屏渲染测试）
cargo test --release

# 编译 Release 单文件可执行程序
cargo build --release
```

编译产物位于 `target\release\reims-gui.exe`。

### 可选命令行参数与环境变量

- `--tray` / `--minimized`：启动时直接隐藏到系统托盘
- `--write-ico [path]`：导出 64×64 桌面图标 `.ico` 文件
- `REIMS_CTL_DATA_DIR` / `REIMS_CTL_CONFIG_DIR` / `XDG_CACHE_HOME`：自定义虚拟机数据、配置与缓存目录（未设置时默认保存在 `%USERPROFILE%\.reims-vgpu`）

## 声明与致谢

- 底层虚拟化与 vGPU 驱动由 [`steelbrain/reims-vgpu`](https://github.com/steelbrain/reims-vgpu) 提供。
- 界面框架使用 [`DEEIX-AI/cpui`](https://github.com/DEEIX-AI/cpui)（`cpui` / `cpui-desktop` / `cpui-notify`）。
- 本项目不分发任何 macOS 系统镜像或版权文件，创建虚拟机所需的 macOS 镜像请由用户自行合法获取并提供。

## License

[MIT](./LICENSE)
