<p align="center">
  <img src="assets/icon.png" alt="Lion SSH" width="96" height="96">
</p>

<h1 align="center">Lion SSH</h1>

<p align="center"><a href="README.md">简体中文</a> · <strong>English</strong></p>

<p align="center">
  <strong>Desktop SSH for GPU servers and Slurm clusters</strong>
  <br>
  Submit jobs, check GPU usage, follow training logs and download results over SFTP.
</p>

<p align="center">
  <a href="#download"><strong>Download</strong></a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#features">Features</a> ·
  <a href="#faq">FAQ</a> ·
  <a href="#development">Development</a>
</p>

## Workspace preview

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/screenshots/workspace-en.png">
  <img src="assets/screenshots/demo-en.gif" alt="Filter eight GPUs down to the three used by your jobs, inspect processes on GPU 0 and open Slurm resource details and training logs">
</picture>

<p align="center"><sub>GPU processes and Slurm jobs · Demo data · <a href="assets/screenshots/workspace-en.png">Still image</a></sub></p>

## Download

[Latest release](https://github.com/ZjDing42/LionSSH/releases/latest) · [v1.17.2 release notes](.github/release-notes/v1.17.2.md#english) · [All releases](https://github.com/ZjDing42/LionSSH/releases)

| Platform | v1.17.2 files | How to run |
| --- | --- | --- |
| Windows x64 | [Installer](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-windows-x64-setup.exe) · [Portable ZIP](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-windows-x64-portable.zip) | Run the EXE or unzip all files and open `Lion SSH.exe`. |
| macOS · Apple Silicon | [DMG](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-macos-aarch64.dmg) | Drag Lion SSH onto the folder icon in the DMG. |
| Linux x86_64 | [AppImage](https://github.com/ZjDing42/LionSSH/releases/download/v1.17.2/Lion-SSH-1.17.2-linux-x86_64.AppImage) | Allow the file to run as a program, then open it. |

<details>
<summary>Windows runtime, first launch on macOS and Intel Mac support</summary>

- **Windows** requires the [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/). The installer downloads it if missing. For the portable build, install the runtime separately if needed. The default installation folder is `%LOCALAPPDATA%\Programs\Lion SSH`.
- **macOS** packages use an ad hoc signature. They lack Developer ID signing and Apple notarization. If macOS blocks the app after you copy it to Applications, verify the download source before following [Apple’s instructions](https://support.apple.com/en-us/102445).
- **Intel Macs** are supported through [v1.12.0](https://github.com/ZjDing42/LionSSH/releases/tag/v1.12.0).

</details>

## Quick start

1. Select **Add device** in the sidebar. Import a host from your local SSH config or enter a name, server address, port, username and authentication details.
2. Select **Save device** → **Connect**. On first connection, compare the host fingerprint with the one supplied by your administrator. If they match, select **Confirm and trust**.
3. Under **Tools**, open **File manager** to upload scripts and **Terminal** to run them. On a Slurm cluster, use **Slurm jobs** to check the queue and read logs.

## Features

- **Monitor NVIDIA GPUs.** Switch between **All** and **Mine** to check idle GPUs, utilization and memory usage. Select a GPU to see who owns each process and how long it has been running.
- **Inspect Slurm jobs.** Check pending reasons, priority, assigned nodes and GPU IDs. Switch between your running jobs to follow `.out` and `.err` logs. You can cancel your own jobs after confirmation.
- **Connect over SSH.** Use a password, keyboard-interactive authentication, a private key or an SSH agent. Sync settings from your local SSH config, test each jump host and keep separate terminal tabs for each server.
- **Work with remote files.** Drag and drop folders over SFTP, copy files between servers, edit code and preview images. The editor detects conflicting changes before saving.
- **Forward ports.** Use local or remote forwarding to access services such as JupyterLab or TensorBoard. Each tunnel has its own health checks and automatic recovery.
- **Track system resources.** Open **Task manager** in a separate window to filter Linux processes by user and track CPU, memory, disk and network activity. In **My storage**, check disk usage and preview your temporary files before cleanup.

## FAQ

<details>
<summary>How do I see my job’s GPUs if the login node has none?</summary>

Select **Mine** next to **GPU monitoring**, then **Show GPU details**. Lion SSH tries to sample GPUs inside your running Slurm jobs. On ordinary Linux servers, it filters GPUs by process owner. Pausing automatic checks closes any sampling channels inside jobs.

On a regular GPU server, you can stop only your own processes. Ending a process does not explicitly cancel its Slurm job. To stop the whole job, select **Delete** on its row in **Slurm jobs** and check the job ID before confirming.

</details>

<details>
<summary>How do I connect through multiple jump hosts?</summary>

Add the jump hosts in connection order and configure authentication for each one. **Test connection** checks the route up to the selected hop. Testing the destination checks the entire chain. Each jump host must allow SSH TCP forwarding to the next host.

If **Sync with local file** is enabled, turn it off before editing connection settings manually.

</details>

<details>
<summary>What happens to terminal sessions when I switch servers or close the window?</summary>

Sessions and monitoring stay active when you switch servers or pages, or hide the window in the system tray. Quitting the app closes the sessions. After an SSH disconnect, reconnect and open a new terminal.

Double-click a tab to edit its label. Right-click to copy selected text or paste when nothing is selected. You can also use `Ctrl+Shift+C` and `Ctrl+Shift+V`.

</details>

<details>
<summary>How do I navigate folders, edit files and copy between servers?</summary>

- Click a folder to expand or collapse it. Select the arrow on the right to enter it. In the path field, use `Tab` to complete a path and `Enter` to go there.
- Open text files or images in separate tabs. The editor supports syntax highlighting, search and replace, and undo. Save with `Ctrl+S` or `Cmd+S`. Hold `Ctrl` and scroll to zoom in or out of an image.
- Drop local files onto the file tree to upload them. To copy between servers, copy files or folders on one device, switch to the destination and paste. Right-click a transfer to pause, resume, retry or resolve a name conflict.

</details>

<details>
<summary>How can I keep drafts and resume transfers after a disconnect?</summary>

- **Unsaved edits.** Save a local copy while the server is offline. Review drafts before quitting, installing an update or removing a device. Drafts held only in memory cannot survive a crash.
- **Interrupted transfers.** Reconnect to the original server during the same app session to resume. A change to the host, port, username or jump hosts pauses the transfer. If an older task lacks destination details, verify the paths, cancel the task and add it again.
- **File limits.** The editor accepts UTF-8 and BOM-marked UTF-16 text up to 5 MiB. Image previews support up to 20 MiB. Larger files can still be transferred. Use the download button to export more than 256 top-level items at once.

</details>

<details>
<summary>How do I change the language and theme?</summary>

Open **Settings** in the lower left. Under **General**, choose Chinese, English or the system language. Under **Appearance**, choose a light, dark or system theme. By default, Chinese system locales use Simplified Chinese and other locales use English.

</details>

<details>
<summary>Where are settings and credentials stored?</summary>

Both Windows editions use `data/` beside the executable. macOS and Linux use `tools.lion.ssh/` inside the system’s per-user data directory. Set `LION_DATA_DIR` to override the location. The system’s secure storage protects saved passwords and key passphrases under your current account.

</details>

## Development

Lion SSH uses **Tauri 2, Rust, Vue 3 and TypeScript**. Release packages run without Node.js. To build from source, install Node.js 22.12+, Rust 1.90+ and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```sh
git clone https://github.com/ZjDing42/LionSSH.git
cd LionSSH
npm ci
npm start
```

Use `npm test` for the Rust and Node.js test suites. On Windows, configure [Tauri updater signing](https://v2.tauri.app/plugin/updater/) and run `npm run dist:win` to create the installer and portable archive in `release/`.

## Feedback and license

Use [GitHub Issues](https://github.com/ZjDing42/LionSSH/issues) for bug reports and suggestions. Include your operating system, app version, steps to reproduce and any errors. Redact host addresses, usernames and credentials from logs and screenshots.

Lion SSH uses the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) (`LicenseRef-MITNC-1.0`). Third-party dependencies retain their respective licenses and copyright notices.
