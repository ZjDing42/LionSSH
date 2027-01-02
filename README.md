<p align="center">
  <img src="assets/icon.png" alt="Lion SSH" width="96" height="96">
</p>

<h1 align="center">Lion SSH</h1>

<p align="center"><strong>简体中文</strong> · <a href="README.en.md">English</a></p>

<p align="center">
  <strong>面向 GPU 服务器和 Slurm 集群的桌面 SSH 客户端</strong>
  <br>
  在终端提交作业，查看显卡占用，跟踪训练日志，再用 SFTP 取回结果。
</p>

<p align="center">
  <a href="#下载"><strong>下载</strong></a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#主要功能">主要功能</a> ·
  <a href="#常见问题">常见问题</a> ·
  <a href="#本地开发">本地开发</a>
</p>

## 工作台预览

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/screenshots/workspace-zh.png">
  <img src="assets/screenshots/demo-zh.gif" alt="从 8 张 GPU 的总览切换到个人视图，查看 GPU 0 上的进程、Slurm 作业的资源分配和训练日志">
</picture>

<p align="center"><sub>GPU 进程与 Slurm 作业 · 演示数据 · <a href="assets/screenshots/workspace-zh.png">静态截图</a></sub></p>

## 下载

[最新版本](https://github.com/ZjDing42/LionSSH/releases/latest) · [v1.17.2 更新说明](.github/release-notes/v1.17.2.md) · [历史版本](https://github.com/ZjDing42/LionSSH/releases)

| 平台 | v1.17.2 下载 | 启动方式 |
| --- | --- | --- |
| Windows x64 | [安装版 EXE](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-windows-x64-setup.exe) · [便携版 ZIP](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-windows-x64-portable.zip) | 运行安装包，或解压整个 ZIP 后打开 `Lion SSH.exe` |
| macOS · Apple Silicon | [DMG](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-macos-aarch64.dmg) | 将 Lion SSH 拖入「应用程序」 |
| Linux x86_64 | [AppImage](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-linux-x86_64.AppImage) | 在文件属性中允许作为程序执行，然后双击运行 |

<details>
<summary>Windows 运行环境、macOS 首次打开与 Intel Mac 支持</summary>

- **Windows** 需要 [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/)。安装版会在缺少时下载，便携版需自行安装。默认安装目录为 `%LOCALAPPDATA%\Programs\Lion SSH`。
- **macOS** 发行包使用临时签名，尚未使用 Developer ID 签名或通过 Apple 公证。若系统阻止打开，请先确认下载来源可信，再按照 [Apple 的说明](https://support.apple.com/zh-cn/102445)操作。
- **Intel Mac** 最后一个支持版本为 [v1.12.0](https://github.com/ZjDing42/LionSSH/releases/tag/v1.12.0)。

</details>

## 快速开始

1. 在左侧点击**添加设备**，从本地 SSH 配置导入主机，或手动填写设备名称、地址、端口、用户名和认证信息。
2. 点击**保存设备** → **连接设备**。首次连接时，核对管理员提供的主机指纹，一致后点击**确认并信任**。
3. 在**小工具**中打开**文件管理器**上传脚本，再打开**终端**运行命令。连接 Slurm 集群后，可在**Slurm 作业**中查看队列和日志。

## 主要功能

- **GPU 监测**　在「全部」与「个人」之间切换，查看 NVIDIA 显卡的空闲数量、利用率和显存占用。点击单张卡可查看进程、用户和运行时长。
- **Slurm 作业**　查看排队原因、优先级、节点和分配的 GPU 编号。可在日志窗口切换自己正在运行的作业，跟踪 `.out` 和 `.err` 输出，也可在列表中确认后取消作业。
- **SSH 与终端**　支持密码、交互式认证、私钥和 SSH Agent。可从本地 SSH 配置单向同步连接信息，逐级测试跳板机。每台服务器保留独立的终端标签页。
- **远程文件**　通过 SFTP 拖放文件夹、跨服务器复制文件，直接编辑代码或预览图片。若远端文件已被修改，保存时会提示冲突。
- **端口隧道**　配置正向或反向转发，在本机访问远程 JupyterLab、TensorBoard 等服务。每条隧道独立检测连通性并自动恢复。
- **任务管理器与存储**　在独立窗口按用户筛选 Linux 进程，查看 CPU、内存、磁盘和网络活动。在「我的空间」统计个人用量，预览后清理自己的临时文件。

## 常见问题

<details>
<summary>登录节点没有显卡，怎样查看作业分到的 GPU？</summary>

在「显卡监测」标题旁切换到「个人」，再点击「查看显卡详情」。Lion SSH 会尝试在你正在运行的 Slurm 作业内采样。普通 Linux 服务器则按进程所属用户筛选。暂停自动检测会关闭作业内的采样通道。

在普通 GPU 进程表中，只能结束自己的进程。结束单个进程不会主动取消 Slurm 作业。如需停止整个作业，请在「Slurm 作业」中找到对应行，点击「删除」并核对作业编号后确认。

</details>

<details>
<summary>怎样通过多级跳板机连接？</summary>

添加或编辑设备时，按连接顺序添加跳板机，分别设置认证信息。点击某一级的「测试连接」可检查到该级为止的链路，测试目标服务器则会经过全部跳板机。各级跳板机需允许 SSH TCP 转发至下一台主机。

若已勾选「与本地文件同步」，请先取消勾选再手动修改连接信息。

</details>

<details>
<summary>切换设备或关闭窗口后，终端会话还在吗？</summary>

切换设备、页面或将窗口隐藏到系统托盘时，会话和监测继续运行。退出应用会关闭会话。SSH 断线后，请重连并新建终端。

双击终端标签可修改备注。选中文字后右键复制，无选区时右键粘贴，也可以用 `Ctrl+Shift+C` 和 `Ctrl+Shift+V`。

</details>

<details>
<summary>如何进入远程目录、编辑文件或跨服务器复制？</summary>

- 单击文件夹可展开或折叠，点击该行右侧的箭头可进入目录。也可在路径框中用 `Tab` 补全，按 `Enter` 跳转。
- 在多个标签页中编辑文本或预览图片。编辑器支持语法高亮、查找替换和撤销，按 `Ctrl+S` 或 `Cmd+S` 保存。预览图片时可按住 `Ctrl` 滚动鼠标滚轮缩放。
- 将本地文件拖到左侧文件树即可上传。跨服务器复制时，在源设备复制文件或文件夹，再切换到目标设备粘贴。右键点击传输任务可暂停、继续、重试或处理同名冲突。

</details>

<details>
<summary>断线后如何保留草稿、继续传输？</summary>

- **未保存的编辑**　在服务器离线时可另存到本地。退出、安装更新或移除设备前可集中检查草稿。仅保存在内存中的草稿无法在应用崩溃后恢复。
- **中断的传输**　在同一次应用运行期间，重连原服务器后可续传。主机、端口、用户名或跳板链发生变化时任务会暂停。旧版任务若缺少目标信息，请核对路径后取消并重新添加。
- **文件大小**　文本编辑上限为 5 MiB，支持 UTF-8 和带 BOM 的 UTF-16。图片预览上限为 20 MiB。更大的文件仍可传输。一次拖出超过 256 个顶层项目时，请改用下载按钮。

</details>

<details>
<summary>如何切换语言和主题？</summary>

左下角「设置」→「通用」可切换中文、English 或跟随系统。「外观」可选择白天、夜晚或跟随系统。默认语言跟随系统，中文环境显示简体中文，其他环境显示英文。

</details>

<details>
<summary>配置和凭据保存在哪里？</summary>

Windows 安装版和便携版均使用主程序旁的 `data/`。macOS 和 Linux 使用系统用户数据目录下的 `tools.lion.ssh/`。可通过 `LION_DATA_DIR` 指定数据目录。记住的密码和私钥口令由当前系统账户的安全存储保护。

</details>

## 本地开发

Lion SSH 使用 **Tauri 2、Rust、Vue 3 和 TypeScript**。运行发行版无需 Node.js。开发需安装 Node.js 22.12+、Rust 1.90+ 和 [Tauri 前置依赖](https://v2.tauri.app/zh-cn/start/prerequisites/)。

```sh
git clone https://github.com/ZjDing42/LionSSH.git
cd LionSSH
npm ci
npm start
```

使用 `npm test` 运行 Rust 和 Node.js 测试。在 Windows 上配置 [Tauri 更新签名](https://v2.tauri.app/plugin/updater/) 后，运行 `npm run dist:win` 可在 `release/` 生成安装包和便携包。

## 反馈与许可

欢迎通过 [GitHub Issues](https://github.com/ZjDing42/LionSSH/issues) 报告问题或提出建议。请附上操作系统、应用版本、复现步骤和报错信息。分享截图或日志前，请隐去主机地址、用户名和凭据。

本项目采用 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)（`LicenseRef-MITNC-1.0`）。第三方依赖保留各自的许可证与版权声明。
