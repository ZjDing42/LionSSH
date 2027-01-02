#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod background;
mod crypto;
mod detached;
mod file_drag;
mod file_drop;
mod files;
mod gpu_process;
mod locale;
mod model;
mod monitor;
mod service;
mod ssh;
mod ssh_config;
mod store;
mod task_manager;
mod terminal;
mod transfers;
mod updater;
mod verification;
#[cfg(windows)]
mod webview_memory;

use serde_json::Value;
use service::Service;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    Emitter, EventTarget, Manager, WebviewWindowBuilder,
};
use tauri_plugin_opener::OpenerExt;

fn show_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_skip_taskbar(false);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn request_quit(app: &tauri::AppHandle, service: &Arc<Service>) {
    if service.quitting.load(Ordering::SeqCst) {
        return;
    }
    if !service.editors_used.load(Ordering::SeqCst) {
        service.quit(app);
        return;
    }
    // Never force-close an editor on a missing or delayed renderer response.
    show_window(app);
    let _ = app.emit_to(EventTarget::webview_window("main"), "lion:quit-requested", ());
}

// JSON escaping can use six bytes per text byte, plus the file metadata.
const FILE_SAVE_REQUEST_LIMIT: usize = files::TEXT_LIMIT * 6 + 64 * 1024;
const DETACHED_SNAPSHOT_REQUEST_LIMIT: usize = 256 * 1024 * 1024;

fn validate_request_size(method: &str, args: &[Value]) -> Result<(), String> {
    let limit = if method == "draft-local-copy" || (method == "files" && args.first().and_then(Value::as_str) == Some("save")) {
        FILE_SAVE_REQUEST_LIMIT
    } else if matches!(
        method,
        "detached-open" | "detached-save-snapshot" | "detached-flush-done"
    ) {
        DETACHED_SNAPSHOT_REQUEST_LIMIT
    } else {
        2 * 1024 * 1024
    };
    if args.len() > 4 || serde_json::to_vec(args).map_err(|_| "请求格式无效")?.len() > limit {
        return Err("请求内容过长".into());
    }
    Ok(())
}

#[tauri::command]
async fn lion_background_image(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Service>>,
    revision: Option<u64>,
    staged_token: Option<String>,
) -> Result<tauri::ipc::Response, String> {
    let detached = window.state::<Arc<detached::DetachedManager>>();
    let key = detached.lookup(window.label());
    let bytes = match (revision, staged_token) {
        (Some(revision), None) => {
            detached::authorize_request(window.label(), key.as_ref(), "background-image", &[])?;
            state.background_image(revision).await?
        }
        (None, Some(token)) => {
            detached::authorize_request(window.label(), key.as_ref(), "staged-background-image", &[])?;
            let token = uuid::Uuid::parse_str(&token).map_err(|_| "外观设置参数无效")?;
            state.staged_background_image(token).await?
        }
        _ => return Err("外观设置参数无效".into()),
    };
    Ok(tauri::ipc::Response::new(bytes))
}

#[tauri::command]
async fn lion_request(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<Service>>,
    method: String,
    args: Vec<Value>,
) -> Result<Value, String> {
    let detached = app.state::<Arc<detached::DetachedManager>>().inner().clone();
    let window_key = if window.label() == "main" {
        None
    } else {
        detached.lookup(window.label())
    };
    detached::authorize_request(window.label(), window_key.as_ref(), &method, &args)?;
    if state.quitting.load(Ordering::SeqCst) {
        return Err("应用正在关闭".into());
    }
    validate_request_size(&method, &args)?;
    if method == "draft-review" {
        let action = args.first().and_then(Value::as_str).ok_or("文件操作参数无效")?;
        let profile = args.get(1).and_then(Value::as_str);
        return detached.review_drafts(&app, state.inner(), action, profile).await;
    }
    if method == "draft-local-copy" {
        let draft = args.first().ok_or("文件操作参数无效")?;
        let text = files::field(draft, "text")?;
        let bytes = files::encode_text(text, files::field(draft, "encoding")?)?;
        let name = files::field(draft, "name")?.rsplit(['/', '\\']).next().unwrap_or("draft.txt");
        let Some(file) = rfd::AsyncFileDialog::new().set_file_name(name).save_file().await else {
            return Ok(Value::Bool(false));
        };
        let path = file.path().to_path_buf();
        tauri::async_runtime::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
            temp.write_all(&bytes)?;
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(())
        }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        return Ok(Value::Bool(true));
    }
    if method == "quit-confirmed" {
        state.quit(&app);
        return Ok(Value::Null);
    }
    if method == "initial" {
        if let Some(key) = &window_key {
            return state.detached_initial(&key.profile_id).await;
        }
    }
    if [
        "get-update-state",
        "check-update",
        "install-update",
        "open-update-download",
    ]
    .contains(&method.as_str())
    {
        if !args.is_empty() {
            return Err("更新操作不接受参数".into());
        }
        let updates = app.state::<Arc<updater::UpdateManager>>().inner().clone();
        return match method.as_str() {
            "open-update-download" => app
                .opener()
                .open_url(
                    "https://github.com/ZjDing42/LionSSH/releases/latest",
                    None::<&str>,
                )
                .map(|_| Value::Null)
                .map_err(|error| error.to_string()),
            "get-update-state" => Ok(updates.state()),
            "check-update" => updates.check().await,
            _ => {
                let prepared = updates.prepare().await?;
                if state.quitting.load(Ordering::SeqCst) {
                    return Err("应用正在关闭".into());
                }
                state.shutdown().await;
                let installed = tauri::async_runtime::spawn_blocking(move || prepared.install())
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                match installed {
                    Ok(updater::InstallDisposition::Exit) => {
                        updates.stop();
                        state.finished.store(true, Ordering::SeqCst);
                        app.exit(0);
                        Ok(Value::Null)
                    }
                    Ok(updater::InstallDisposition::Restart) => {
                        updates.stop();
                        state.finished.store(true, Ordering::SeqCst);
                        app.restart();
                    }
                    Err(error) => {
                        state.resume_after_failed_update();
                        Err(error)
                    }
                }
            }
        };
    }
    if method == "open-web-link" {
        if args.len() != 1 {
            return Err("网页链接参数无效".into());
        }
        let url = terminal::web_url(args[0].as_str().ok_or("网页链接参数无效")?)?;
        return app
            .opener()
            .open_url(url, None::<&str>)
            .map(|_| Value::Null)
            .map_err(|error| error.to_string());
    }
    if method == "files-drop-region" {
        if args.len() != 1 {
            return Err("拖放区域参数无效".into());
        }
        let region = serde_json::from_value(args[0].clone()).map_err(|_| "拖放区域参数无效")?;
        app.state::<Arc<file_drop::DropState>>()
            .update(window.label(), region)?;
        return Ok(Value::Null);
    }
    if method == "files-drag" {
        if args.len() != 1 {
            return Err("拖放参数无效".into());
        }
        let sources = serde_json::from_value(args[0].clone()).map_err(|_| "拖放来源无效")?;
        file_drag::start(window, state.inner().clone(), sources).await?;
        return Ok(Value::Null);
    }
    if method == "files-dialog" {
        if args.len() != 1 {
            return Err("文件选择参数无效".into());
        }
        let kind = args[0].as_str().ok_or("文件选择参数无效")?;
        let mut dialog = rfd::AsyncFileDialog::new();
        if kind == "download" {
            if let Some(directory) = state.files.download_directory.lock().unwrap().clone() {
                dialog = dialog.set_directory(directory);
            }
        }
        let selected = match kind {
            "upload-files" => {
                dialog
                    .set_title(locale::text(
                        state.resolved_language(),
                        "选择上传文件",
                        "Select files to upload",
                    ))
                    .pick_files()
                    .await
            }
            "upload-folder" | "download" => dialog
                .set_title(locale::text(
                    state.resolved_language(),
                    "选择文件夹",
                    "Select a folder",
                ))
                .pick_folder()
                .await
                .map(|f| vec![f]),
            _ => return Err("不支持的文件选择操作".into()),
        };
        if kind == "download" {
            if let Some(folder) = selected.as_ref().and_then(|s| s.first()) {
                *state.files.download_directory.lock().unwrap() = Some(folder.path().to_path_buf());
            }
        }
        return Ok(selected
            .map(|paths| {
                serde_json::json!(paths
                    .iter()
                    .map(|f| f.path().to_string_lossy().into_owned())
                    .collect::<Vec<_>>())
            })
            .unwrap_or(Value::Null));
    }
    if method == "pick-background-image" {
        if !args.is_empty() {
            return Err("外观设置参数无效".into());
        }
        let selected = rfd::AsyncFileDialog::new()
            .set_title(locale::text(
                state.resolved_language(),
                "选择背景图片",
                "Choose background image",
            ))
            .add_filter(
                locale::text(state.resolved_language(), "图片", "Images"),
                background::EXTENSIONS,
            )
            .pick_file()
            .await;
        return match selected {
            Some(file) => state.stage_background(file.path().to_path_buf()).await,
            None => Ok(Value::Null),
        };
    }
    if method == "pick-ssh-config-file" && args.is_empty() {
        return Ok(rfd::AsyncFileDialog::new()
            .pick_file()
            .await
            .map(|f| serde_json::json!(f.path()))
            .unwrap_or(Value::Null));
    }
    if method == "pick-key" {
        if !args.is_empty() {
            return Err("选择密钥的请求格式无效".into());
        }
        let selected = rfd::AsyncFileDialog::new()
            .set_title(locale::text(
                state.resolved_language(),
                "选择 SSH 私钥",
                "Select an SSH private key",
            ))
            .pick_file()
            .await;
        return Ok(selected
            .map(|file| Value::String(file.path().to_string_lossy().into_owned()))
            .unwrap_or(Value::Null));
    }
    if method == "detached-list" {
        return Ok(serde_json::json!(detached.list()));
    }
    if method == "detached-open" {
        if args.len() < 2 || args.len() > 3 {
            return Err("独立窗口参数无效".into());
        }
        let kind = detached::DetachedKind::parse(args[0].as_str().ok_or("独立窗口类型无效")?)?;
        let profile_id = args[1].as_str().ok_or("设备标识无效")?.to_owned();
        let snapshot = args.get(2).cloned().filter(|v| !v.is_null());
        let entry = detached
            .open(
                &app,
                state.data_dir(),
                state.inner(),
                detached::DetachedKey { profile_id, kind },
                snapshot,
            )
            .await?;
        return Ok(serde_json::to_value(entry).map_err(|e| e.to_string())?);
    }
    if method == "detached-reclaim" {
        if args.len() != 2 {
            return Err("独立窗口参数无效".into());
        }
        let kind = detached::DetachedKind::parse(args[0].as_str().ok_or("独立窗口类型无效")?)?;
        let profile_id = args[1].as_str().ok_or("设备标识无效")?.to_owned();
        let snapshot = detached
            .reclaim(&app, detached::DetachedKey { profile_id, kind })
            .await?;
        return Ok(snapshot);
    }
    if method == "detached-peek-snapshot" {
        let key = if let Some(key) = window_key.clone() {
            key
        } else {
            if args.len() != 2 {
                return Err("独立窗口参数无效".into());
            }
            let kind =
                detached::DetachedKind::parse(args[0].as_str().ok_or("独立窗口类型无效")?)?;
            let profile_id = args[1].as_str().ok_or("设备标识无效")?.to_owned();
            detached::DetachedKey { profile_id, kind }
        };
        return Ok(detached
            .peek_snapshot(&key)
            .map(|record| serde_json::json!(record))
            .unwrap_or(Value::Null));
    }
    if method == "detached-commit-snapshot" {
        let (key, revision) = if let Some(key) = window_key.clone() {
            let revision = if args.len() == 1 {
                args[0].as_u64().ok_or("独立窗口状态版本无效")?
            } else if args.len() == 3 {
                let kind =
                    detached::DetachedKind::parse(args[0].as_str().ok_or("独立窗口类型无效")?)?;
                let profile_id = args[1].as_str().ok_or("设备标识无效")?;
                if kind != key.kind || profile_id != key.profile_id {
                    return Err("独立窗口无权提交其他窗口的状态".into());
                }
                args[2].as_u64().ok_or("独立窗口状态版本无效")?
            } else {
                return Err("独立窗口参数无效".into());
            };
            (key, revision)
        } else {
            if args.len() != 3 {
                return Err("独立窗口参数无效".into());
            }
            let kind =
                detached::DetachedKind::parse(args[0].as_str().ok_or("独立窗口类型无效")?)?;
            let profile_id = args[1].as_str().ok_or("设备标识无效")?.to_owned();
            let revision = args[2].as_u64().ok_or("独立窗口状态版本无效")?;
            (detached::DetachedKey { profile_id, kind }, revision)
        };
        return Ok(serde_json::json!(detached.commit_snapshot(&key, revision)));
    }
    if method == "detached-focus-main" {
        if !args.is_empty() {
            return Err("独立窗口参数无效".into());
        }
        show_window(&app);
        return Ok(Value::Null);
    }
    if method == "detached-save-snapshot" {
        let key = window_key.ok_or("独立窗口状态保存来源无效")?;
        if args.len() != 1 {
            return Err("独立窗口状态参数无效".into());
        }
        detached.autosave(window.label(), &key, args[0].clone())?;
        return Ok(Value::Null);
    }
    if method == "detached-flush-done" {
        let key = window_key.ok_or("独立窗口回调来源无效")?;
        if args.is_empty() || args.len() > 2 {
            return Err("独立窗口回调参数无效".into());
        }
        let token = args[0].as_str().ok_or("独立窗口回调凭证无效")?;
        detached.complete_flush(window.label(), token, &key, args.get(1).cloned())?;
        return Ok(Value::Null);
    }
    if !service::PUBLIC_METHODS.contains(&method.as_str()) {
        return Err("不支持的应用操作".into());
    }
    if method == "files" {
        if args.first().and_then(Value::as_str) == Some("read") {
            state.editors_used.store(true, Ordering::SeqCst);
        }
        if let Some(ref key) = window_key {
            if args.len() != 2 {
                return Err("文件操作参数格式不正确".into());
            }
            let action = args[0].as_str().unwrap_or("");
            if action == "transfers" {
                return Ok(state.files.transfers.list_for_profile(&key.profile_id));
            }
            if action == "control" {
                let id = args[1]
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or("传输任务标识无效")?;
                if !state.files.transfers.can_control(id, &args[1], &key.profile_id) {
                    return Err("独立文件窗口无权操作其他服务器的传输任务".into());
                }
            }
        }
    }
    if method == "set-theme" && args.first().and_then(Value::as_str) == Some("system") {
        state
            .request(
                "native-theme",
                vec![Value::String(service::system_theme("light"))],
            )
            .await?;
    }
    let deleted_profile_id = if method == "delete-profile" {
        args.first().and_then(Value::as_str).map(str::to_owned)
    } else {
        None
    };
    let mut result = state.request(&method, args).await?;
    if method == "initial" {
        result["update"] = app.state::<Arc<updater::UpdateManager>>().state();
        result["detachedWindows"] = serde_json::json!(detached.list());
        service::apply_theme(&app, &result["theme"]);
        apply_language(&app, &result["language"]);
    } else if method == "set-theme" {
        service::apply_theme(&app, &result);
    } else if method == "delete-profile" {
        if let Some(profile_id) = deleted_profile_id {
            detached.clear_profile(&app, &profile_id).await;
        }
    } else if matches!(method.as_str(), "save-profile" | "set-language") {
        if method == "save-profile" {
            detached.emit_profile_updated(&app, &result);
        }
        if let Ok(names) = state.profile_names().await {
            detached.refresh_titles(&app, &names, state.resolved_language());
        }
    }
    Ok(result)
}

fn tray_menu(app: &tauri::AppHandle, language: &str) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(
        app,
        "open",
        locale::text(language, "打开软件", "Open Lion SSH"),
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(
        app,
        "quit",
        locale::text(language, "关闭软件", "Quit Lion SSH"),
        true,
        None::<&str>,
    )?;
    Menu::with_items(app, &[&open, &separator, &quit])
}

pub fn apply_language(app: &tauri::AppHandle, language: &Value) {
    if let Some(tray) = app.tray_by_id("lion-tray") {
        if let Ok(menu) = tray_menu(app, language["resolved"].as_str().unwrap_or("en")) {
            let _ = tray.set_menu(Some(menu));
        }
    }
}

fn install_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let language = app
        .try_state::<Arc<Service>>()
        .map(|service| service.resolved_language())
        .unwrap_or_else(locale::system_language);
    let menu = tray_menu(app, language)?;
    let mut builder = TrayIconBuilder::with_id("lion-tray")
        .tooltip("Lion SSH")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_window(app),
            "quit" => {
                if let Some(state) = app.try_state::<Arc<Service>>() {
                    request_quit(app, &state);
                }
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn main() {
    if let Some(result) = updater::run_portable_helper_from_args() {
        if let Err(error) = &result {
            eprintln!("{error}");
        }
        std::process::exit(i32::from(result.is_err()));
    }
    if std::env::args().any(|arg| arg == "--backend-test") {
        let runtime = tokio::runtime::Runtime::new().expect("无法初始化异步运行时");
        let result = runtime.block_on(verification::run());
        runtime.shutdown_timeout(Duration::from_secs(1));
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    let context = match verification::desktop_context(tauri::generate_context!()) {
        Ok(context) => context,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    let application = tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_window(app)
        }))
        .invoke_handler(tauri::generate_handler![lion_request, lion_background_image])
        .setup(|app| {
            let handle = app.handle().clone();
            let data_dir = service::data_directory().map_err(std::io::Error::other)?;
            let config = app.config().app.windows.first().ok_or("主窗口配置缺失")?;
            let window = WebviewWindowBuilder::from_config(app, config)?
                .disable_drag_drop_handler()
                .data_directory(data_dir.join("webview"))
                .initialization_script(
                    "document.addEventListener('contextmenu', (event) => event.preventDefault(), { capture: true });",
                )
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                .on_navigation(|url| {
                    url.scheme() == "tauri"
                        || url.host_str() == Some("tauri.localhost")
                        || (cfg!(debug_assertions)
                            && url.host_str() == Some("127.0.0.1")
                            && url.port() == Some(1420))
                })
                .build()?;
            #[cfg(windows)]
            webview_memory::install(&window);
            app.manage(std::sync::Arc::new(file_drop::DropState::default()));
            app.manage(detached::DetachedManager::new());
            file_drop::install(&window).map_err(std::io::Error::other)?;
            #[cfg(windows)]
            window.with_webview(|webview| unsafe {
                // Also suppress WebView2's native menus, including before the app mounts.
                let result = webview
                    .controller()
                    .CoreWebView2()
                    .and_then(|core| core.Settings())
                    .and_then(|settings| settings.SetAreDefaultContextMenusEnabled(false));
                if let Err(error) = result {
                    eprintln!("无法关闭 WebView2 默认右键菜单: {error}");
                }
            })?;
            let resolved = match window.theme() {
                Ok(tauri::Theme::Dark) => "dark",
                _ => "light",
            };
            let service = Service::spawn(&handle, &data_dir, &service::system_theme(resolved))
                .map_err(std::io::Error::other)?;
            app.manage(Arc::clone(&service));
            let updates = updater::UpdateManager::new(handle.clone());
            app.manage(Arc::clone(&updates));
            // Verification launches stay offline except for their loopback SSH fixtures.
            if !std::env::args().any(|arg| arg == "--smoke" || arg == "--verification-instance") {
                updates.start();
            }
            service
                .tray_available
                .store(install_tray(&handle).is_ok(), Ordering::SeqCst);
            // Smoke launches use an explicit temporary data directory and exit themselves.
            // This exercises the packaged service without disrupting an existing instance.
            if std::env::args().any(|arg| arg == "--smoke") {
                let _ = window.hide();
                let smoke_app = handle.clone();
                let smoke_service = Arc::clone(&service);
                tauri::async_runtime::spawn(async move {
                    let result = smoke_service.request("initial", vec![]).await;
                    let exit_code = i32::from(result.is_err());
                    if let Some(path) = std::env::var_os("LION_SMOKE_RESULT") {
                        let report = match result {
                            Ok(initial) => serde_json::json!({"ok": true, "initial": initial}),
                            Err(error) => serde_json::json!({"ok": false, "error": error}),
                        };
                        let _ = std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap());
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    smoke_service.quit_with_code(&smoke_app, exit_code);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            let Some(service) = app.try_state::<Arc<Service>>() else {
                return;
            };
            match event {
                tauri::WindowEvent::Destroyed => {
                    file_drop::uninstall(window);
                    if window.label() != "main" {
                        if let Some(detached) =
                            app.try_state::<Arc<detached::DetachedManager>>()
                        {
                            detached.unregister(app, window.label());
                        }
                    }
                }
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if service.finished.load(Ordering::SeqCst) {
                        return;
                    }
                    // Keep every editor alive during install. A failed update
                    // can still resume in these exact windows.
                    api.prevent_close();
                    if service.quitting.load(Ordering::SeqCst) {
                        return;
                    }
                    if window.label() != "main" {
                        if let Some(detached) =
                            app.try_state::<Arc<detached::DetachedManager>>()
                        {
                            detached.request_close_from_user(app, window);
                        }
                        return;
                    }
                    if service.tray_available.load(Ordering::SeqCst) {
                        let _ = window.hide();
                        let _ = window.set_skip_taskbar(true);
                    } else {
                        request_quit(app, &service);
                    }
                }
                tauri::WindowEvent::ThemeChanged(theme) => {
                    let resolved = if *theme == tauri::Theme::Dark {
                        "dark"
                    } else {
                        "light"
                    };
                    let service = Arc::clone(&service);
                    tauri::async_runtime::spawn(async move {
                        let _ = service
                            .request(
                                "native-theme",
                                vec![Value::String(service::system_theme(resolved))],
                            )
                            .await;
                    });
                }
                _ => {}
            }
        })
        .build(context);
    let application = match application {
        Ok(application) => application,
        Err(error) => {
            rfd::MessageDialog::new()
                .set_title(locale::text(
                    locale::system_language(),
                    "Lion SSH 启动失败",
                    "Lion SSH could not start",
                ))
                .set_description(error.to_string())
                .set_level(rfd::MessageLevel::Error)
                .show();
            return;
        }
    };
    application.run(|app, event| {
        if let Some(service) = app.try_state::<Arc<Service>>() {
            match event {
                tauri::RunEvent::ExitRequested { api, .. }
                    if !service.finished.load(Ordering::SeqCst) =>
                {
                    api.prevent_exit();
                    request_quit(app, &service);
                }
                tauri::RunEvent::Exit => {
                    if let Some(updates) = app.try_state::<Arc<updater::UpdateManager>>() {
                        updates.stop();
                    }
                    service.kill();
                }
                _ => {}
            }
        }
    });
}
