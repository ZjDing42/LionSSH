//! Detached window registry, IPC authorization, and workspace state handoff.
mod drafts;
use crate::{file_drop, locale, service::Service};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter, EventTarget, Manager, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex};

const MAX_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const FLUSH_ERROR: &str = "保存独立窗口内容失败，已保留当前窗口";

async fn flush_confirmed(emitted: bool, rx: oneshot::Receiver<bool>, timeout: Duration) -> bool {
    emitted && matches!(tokio::time::timeout(timeout, rx).await, Ok(Ok(true)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetachedKind {
    Terminal,
    Files,
    Tasks,
}

impl DetachedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Files => "files",
            Self::Tasks => "tasks",
        }
    }
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "terminal" => Ok(Self::Terminal),
            "files" => Ok(Self::Files),
            "tasks" => Ok(Self::Tasks),
            _ => Err("不支持的独立窗口类型".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachedKey {
    pub profile_id: String,
    pub kind: DetachedKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetachedEntry {
    pub profile_id: String,
    pub kind: DetachedKind,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotRecord {
    pub revision: u64,
    pub snapshot: Value,
}

struct PendingFlush {
    label: String,
    tx: oneshot::Sender<bool>,
}

struct CloseGuard {
    manager: Arc<DetachedManager>,
    label: String,
    tx: watch::Sender<bool>,
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.manager
            .closing_waiters
            .lock()
            .unwrap()
            .remove(&self.label);
        self.manager
            .closing_labels
            .lock()
            .unwrap()
            .remove(&self.label);
        let _ = self.tx.send(true);
    }
}

#[derive(Default)]
pub struct DetachedManager {
    windows: Mutex<HashMap<DetachedKey, String>>,
    by_label: Mutex<HashMap<String, DetachedKey>>,
    snapshots: Mutex<HashMap<DetachedKey, SnapshotRecord>>,
    pending_flushes: Mutex<HashMap<String, PendingFlush>>,
    draft_review: Mutex<Option<drafts::Review>>,
    closing_labels: Mutex<HashSet<String>>,
    closing_waiters: Mutex<HashMap<String, watch::Receiver<bool>>>,
    op_lock: AsyncMutex<()>,
    next_id: AtomicU64,
    next_snapshot_rev: AtomicU64,
}

impl DetachedManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn lookup(&self, label: &str) -> Option<DetachedKey> {
        self.by_label.lock().unwrap().get(label).cloned()
    }

    pub fn list(&self) -> Vec<DetachedEntry> {
        let windows = self.windows.lock().unwrap();
        let mut entries: Vec<_> = windows
            .iter()
            .map(|(key, label)| DetachedEntry {
                profile_id: key.profile_id.clone(),
                kind: key.kind,
                label: label.clone(),
            })
            .collect();
        entries.sort_by(|a, b| a.label.cmp(&b.label));
        entries
    }

    pub fn put_snapshot(&self, key: &DetachedKey, snapshot: Value) -> Result<Option<u64>, String> {
        if snapshot.is_null() {
            return Ok(None);
        }
        let encoded_len = serde_json::to_vec(&snapshot)
            .map_err(|_| "状态数据格式无效")?
            .len();
        if encoded_len > MAX_SNAPSHOT_BYTES {
            return Err("状态数据过大".into());
        }
        let revision = self.next_snapshot_rev.fetch_add(1, Ordering::SeqCst) + 1;
        self.snapshots
            .lock()
            .unwrap()
            .insert(key.clone(), SnapshotRecord { revision, snapshot });
        Ok(Some(revision))
    }

    pub fn autosave(&self, label: &str, key: &DetachedKey, snapshot: Value) -> Result<(), String> {
        // Finish any in-flight background write before a review takes its
        // authoritative snapshot, including for a newly closed window.
        let review = self.draft_review.lock().unwrap();
        if review.as_ref().is_some_and(|r| r.includes(key)) {
            return Ok(());
        }
        // Serialize background writes with closing so a late autosave cannot replace the final snapshot.
        let registrations = self.by_label.lock().unwrap();
        let closing = self.closing_labels.lock().unwrap();
        if registrations.get(label) == Some(key) && !closing.contains(label) {
            self.put_snapshot(key, snapshot)?;
        }
        Ok(())
    }

    pub fn peek_snapshot(&self, key: &DetachedKey) -> Option<SnapshotRecord> {
        self.snapshots.lock().unwrap().get(key).cloned()
    }

    pub fn commit_snapshot(&self, key: &DetachedKey, revision: u64) -> bool {
        let mut snapshots = self.snapshots.lock().unwrap();
        if snapshots
            .get(key)
            .is_some_and(|record| record.revision == revision)
        {
            snapshots.remove(key);
            true
        } else {
            false
        }
    }

    pub fn complete_flush(
        &self,
        caller_label: &str,
        token: &str,
        key: &DetachedKey,
        snapshot: Option<Value>,
    ) -> Result<(), String> {
        let pending = {
            let mut guard = self.pending_flushes.lock().unwrap();
            if guard
                .get(token)
                .is_some_and(|entry| entry.label == caller_label)
            {
                guard.remove(token)
            } else {
                None
            }
        };
        let Some(entry) = pending else {
            return Err("独立窗口回调凭证无效".into());
        };
        if key.kind == DetachedKind::Files
            && !snapshot.as_ref().is_some_and(|s| s["tabs"].is_array())
        {
            let _ = entry.tx.send(false);
            return Err(FLUSH_ERROR.into());
        }
        if let Some(snapshot) = snapshot {
            match self.put_snapshot(key, snapshot) {
                Ok(_) => {
                    let _ = entry.tx.send(true);
                    Ok(())
                }
                Err(error) => {
                    let _ = entry.tx.send(false);
                    Err(error)
                }
            }
        } else {
            let _ = entry.tx.send(true);
            Ok(())
        }
    }

    pub fn is_closing(&self, label: &str) -> bool {
        self.closing_labels.lock().unwrap().contains(label)
    }

    fn emit_list(&self, app: &AppHandle) {
        let _ = app.emit_to(
            EventTarget::webview_window("main"),
            "lion:detached-windows",
            json!(self.list()),
        );
    }

    pub fn emit_profile_updated(&self, app: &AppHandle, profile: &Value) {
        let Some(profile_id) = profile["id"].as_str() else {
            return;
        };
        let labels: Vec<String> = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.profile_id == profile_id)
            .map(|(_, label)| label.clone())
            .collect();
        for label in labels {
            let _ = app.emit_to(
                EventTarget::webview_window(&label),
                "lion:profile-updated",
                profile.clone(),
            );
        }
    }

    pub fn emit_scoped(&self, app: &AppHandle, event: &str, payload: Value) {
        let _ = app.emit_to(EventTarget::webview_window("main"), event, &payload);
        let payload = if event == "lion:state" {
            let Some(connection) = crate::service::state_events::detached_state(&payload) else {
                return;
            };
            connection
        } else {
            payload
        };
        let entries = self.list();
        if entries.is_empty() {
            return;
        }
        let targets: Vec<String> = match event {
            "lion:theme" | "lion:appearance" | "lion:language" | "lion:shutdown" => {
                entries.into_iter().map(|entry| entry.label).collect()
            }
            "lion:host-key" | "lion:backend-error" | "lion:update" | "lion:detached-windows" => {
                Vec::new()
            }
            "lion:state" => {
                let Some(profile_id) = payload["profileId"].as_str() else {
                    return;
                };
                entries
                    .into_iter()
                    .filter(|entry| entry.profile_id == profile_id)
                    .map(|entry| entry.label)
                    .collect()
            }
            "lion:files" => entries
                .into_iter()
                .filter(|entry| {
                    entry.kind == DetachedKind::Files
                        && file_event_targets_profile(&payload, &entry.profile_id)
                })
                .map(|entry| entry.label)
                .collect(),
            _ => Vec::new(),
        };
        for label in targets {
            let _ = app.emit_to(EventTarget::webview_window(&label), event, &payload);
        }
    }

    pub async fn open(
        &self,
        app: &AppHandle,
        data_dir: &Path,
        service: &Service,
        key: DetachedKey,
        snapshot: Option<Value>,
    ) -> Result<DetachedEntry, String> {
        let _op = self.op_lock.lock().await;
        if self.reviewing(&key) {
            return Err("正在检查未保存的文件".into());
        }
        if service.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        let profile_name = service.profile_name(&key.profile_id).await?;
        if let Some(snapshot) = snapshot {
            self.put_snapshot(&key, snapshot)?;
        }
        let existing_label = self.windows.lock().unwrap().get(&key).cloned();
        if let Some(label) = existing_label {
            if let Some(window) = app.get_webview_window(&label) {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
                return Ok(DetachedEntry {
                    profile_id: key.profile_id,
                    kind: key.kind,
                    label,
                });
            }
            self.unregister(app, &label);
        }

        let seq = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let label = format!("detached-{}-{seq}", key.kind.as_str());
        let title = window_title(&profile_name, key.kind, service.resolved_language());
        let url_path = format!(
            "index.html?detached={}&profileId={}",
            key.kind.as_str(),
            encode_query(&key.profile_id)
        );
        // Register the label before building so initial startup IPC is immediately authorized.
        {
            let mut windows = self.windows.lock().unwrap();
            let mut by_label = self.by_label.lock().unwrap();
            windows.insert(key.clone(), label.clone());
            by_label.insert(label.clone(), key.clone());
        }
        let builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::App(PathBuf::from(url_path)))
            .title(title)
            .inner_size(1120.0, 760.0)
            .min_inner_size(720.0, 480.0)
            .center()
            .decorations(true)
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
            });

        let window = match builder.build() {
            Ok(window) => window,
            Err(error) => {
                self.remove_registration(&label);
                return Err(error.to_string());
            }
        };
        #[cfg(windows)]
        crate::webview_memory::install(&window);
        let native_theme = match service.theme_preference_value().as_deref() {
            Some("dark") => Some(tauri::Theme::Dark),
            Some("light") => Some(tauri::Theme::Light),
            _ => None,
        };
        let _ = window.set_theme(native_theme);

        #[cfg(windows)]
        if let Err(error) = window.with_webview(|webview| unsafe {
            let result = webview
                .controller()
                .CoreWebView2()
                .and_then(|core| core.Settings())
                .and_then(|settings| settings.SetAreDefaultContextMenusEnabled(false));
            if let Err(error) = result {
                eprintln!("无法关闭独立窗口默认右键菜单: {error}");
            }
        }) {
            self.remove_registration(&label);
            let _ = window.destroy();
            return Err(error.to_string());
        }

        if key.kind == DetachedKind::Files {
            if let Err(error) = file_drop::install_on_ui_thread(&window).await {
                file_drop::uninstall_on_ui_thread(&window).await;
                self.remove_registration(&label);
                let _ = window.destroy();
                return Err(error);
            }
        }

        if service.quitting.load(Ordering::SeqCst) {
            file_drop::uninstall_on_ui_thread(&window).await;
            self.remove_registration(&label);
            let _ = window.destroy();
            return Err("应用正在关闭".into());
        }

        self.emit_list(app);
        Ok(DetachedEntry {
            profile_id: key.profile_id,
            kind: key.kind,
            label,
        })
    }

    async fn flush_and_destroy(
        self: &Arc<Self>,
        app: &AppHandle,
        label: &str,
        event: &str,
    ) -> Result<(), String> {
        enum WaitState {
            Waiting(watch::Receiver<bool>),
            Leader(CloseGuard),
        }
        let state = {
            let mut waiters = self.closing_waiters.lock().unwrap();
            if let Some(rx) = waiters.get(label) {
                WaitState::Waiting(rx.clone())
            } else {
                let (tx, rx) = watch::channel(false);
                waiters.insert(label.to_owned(), rx);
                self.closing_labels.lock().unwrap().insert(label.to_owned());
                WaitState::Leader(CloseGuard {
                    manager: Arc::clone(self),
                    label: label.to_owned(),
                    tx,
                })
            }
        };
        let _guard = match state {
            WaitState::Waiting(mut rx) => {
                let _ = rx.wait_for(|done| *done).await;
                return if self.lookup(label).is_none() { Ok(()) } else { Err(FLUSH_ERROR.into()) };
            }
            WaitState::Leader(guard) => guard,
        };

        if let Some(window) = app.get_webview_window(label) {
            let token = uuid::Uuid::new_v4().to_string();
            let (tx, rx) = oneshot::channel();
            self.pending_flushes.lock().unwrap().insert(
                token.clone(),
                PendingFlush {
                    label: label.to_owned(),
                    tx,
                },
            );
            let emitted = app
                .emit_to(
                    EventTarget::webview_window(label),
                    event,
                    json!({ "token": token }),
                )
                .is_ok();
            let confirmed = flush_confirmed(emitted, rx, FLUSH_TIMEOUT).await;
            self.pending_flushes.lock().unwrap().remove(&token);
            if !confirmed {
                return Err(FLUSH_ERROR.into());
            }
            file_drop::uninstall_on_ui_thread(&window).await;
            window.destroy().map_err(|e| e.to_string())?;
        }
        self.unregister(app, label);
        Ok(())
    }

    pub fn request_close_from_user(self: &Arc<Self>, app: &AppHandle, window: &tauri::Window) {
        let label = window.label().to_owned();
        if self.is_closing(&label) {
            return;
        }
        let owner = Arc::clone(self);
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _op = owner.op_lock.lock().await;
            if owner.lookup(&label).is_some_and(|key| owner.reviewing(&key)) {
                crate::show_window(&app);
                return;
            }
            let _ = owner
                .flush_and_destroy(&app, &label, "lion:detached-close-request")
                .await;
        });
    }

    pub async fn reclaim(self: &Arc<Self>, app: &AppHandle, key: DetachedKey) -> Result<Value, String> {
        let _op = self.op_lock.lock().await;
        if self.reviewing(&key) {
            return Err("正在检查未保存的文件".into());
        }
        let existing_label = self.windows.lock().unwrap().get(&key).cloned();
        if let Some(label) = existing_label {
            self.flush_and_destroy(app, &label, "lion:detached-flush")
                .await?;
        }
        Ok(self
            .peek_snapshot(&key)
            .map(|record| json!(record))
            .unwrap_or(Value::Null))
    }

    fn remove_registration(&self, label: &str) -> bool {
        self.closing_labels.lock().unwrap().remove(label);
        let removed_key = self.by_label.lock().unwrap().remove(label);
        let mut changed = false;
        if let Some(key) = removed_key {
            let mut windows = self.windows.lock().unwrap();
            if windows.get(&key).is_some_and(|current| current == label) {
                windows.remove(&key);
                changed = true;
            }
        }
        changed
    }

    pub fn unregister(&self, app: &AppHandle, label: &str) {
        if self.remove_registration(label) {
            self.emit_list(app);
        }
    }

    pub async fn clear_profile(&self, app: &AppHandle, profile_id: &str) {
        let _op = self.op_lock.lock().await;
        let mut labels = Vec::new();
        {
            let mut windows = self.windows.lock().unwrap();
            let mut by_label = self.by_label.lock().unwrap();
            let keys: Vec<_> = windows
                .keys()
                .filter(|k| k.profile_id == profile_id)
                .cloned()
                .collect();
            for key in keys {
                if let Some(label) = windows.remove(&key) {
                    by_label.remove(&label);
                    self.closing_labels.lock().unwrap().insert(label.clone());
                    labels.push(label);
                }
            }
            self.snapshots
                .lock()
                .unwrap()
                .retain(|key, _| key.profile_id != profile_id);
        }
        for label in &labels {
            if let Some(window) = app.get_webview_window(label) {
                file_drop::uninstall_on_ui_thread(&window).await;
                let _ = window.destroy();
            }
            self.closing_labels.lock().unwrap().remove(label);
        }
        if !labels.is_empty() {
            self.emit_list(app);
        }
    }

    pub fn refresh_titles(
        &self,
        app: &AppHandle,
        profile_names: &HashMap<String, String>,
        language: &str,
    ) {
        let entries = self.list();
        for entry in entries {
            if let Some(name) = profile_names.get(&entry.profile_id) {
                if let Some(window) = app.get_webview_window(&entry.label) {
                    let _ = window.set_title(&window_title(name, entry.kind, language));
                }
            }
        }
    }

    pub async fn close_all(&self, app: &AppHandle) {
        let _op = self.op_lock.lock().await;
        let labels: Vec<String> = {
            let mut windows = self.windows.lock().unwrap();
            let mut by_label = self.by_label.lock().unwrap();
            let all: Vec<String> = windows.values().cloned().collect();
            windows.clear();
            by_label.clear();
            let mut closing = self.closing_labels.lock().unwrap();
            for label in &all {
                closing.insert(label.clone());
            }
            all
        };
        for label in labels {
            if let Some(window) = app.get_webview_window(&label) {
                file_drop::uninstall_on_ui_thread(&window).await;
                let _ = window.destroy();
            }
        }
    }
}

fn file_event_targets_profile(payload: &Value, profile_id: &str) -> bool {
    if payload.get("removed").is_some() {
        return match payload.get("profileIds").and_then(Value::as_array) {
            Some(ids) if !ids.is_empty() => {
                ids.iter().any(|id| id.as_str() == Some(profile_id))
            }
            _ => true,
        };
    }
    if payload["deleteProgress"]["profileId"].as_str() == Some(profile_id) {
        return true;
    }
    if payload["source"]["profileId"].as_str() == Some(profile_id)
        || payload["target"]["profileId"].as_str() == Some(profile_id)
    {
        return true;
    }
    if payload["profileId"].as_str() == Some(profile_id) {
        return true;
    }
    false
}

pub fn window_title(profile_name: &str, kind: DetachedKind, language: &str) -> String {
    let suffix = match kind {
        DetachedKind::Terminal => locale::text(language, "终端", "Terminal"),
        DetachedKind::Files => locale::text(language, "文件管理器", "File manager"),
        DetachedKind::Tasks => locale::text(language, "任务管理器", "Task manager"),
    };
    format!("{profile_name} - {suffix}")
}

fn encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap().to_ascii_uppercase());
            out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap().to_ascii_uppercase());
        }
    }
    out
}

pub fn authorize_request(
    label: &str,
    key: Option<&DetachedKey>,
    method: &str,
    args: &[Value],
) -> Result<(), String> {
    if label == "main" {
        return Ok(());
    }
    let Some(key) = key else {
        return Err("不允许的调用来源".into());
    };
    match method {
        "initial" | "detached-list" | "background-image" => return Ok(()),
        "open-web-link" | "detached-focus-main" => return Ok(()),
        "detached-save-snapshot" | "detached-flush-done" => return Ok(()),
        "detached-peek-snapshot" | "detached-commit-snapshot" => return Ok(()),
        "detached-state-snapshot" => {
            if args.len() == 1 && args[0].as_str() == Some(key.profile_id.as_str()) {
                return Ok(());
            }
            return Err("独立窗口只能访问所属服务器".into());
        }
        "connect" => {
            if args.first().and_then(Value::as_str) == Some(key.profile_id.as_str()) {
                return Ok(());
            }
            return Err("独立窗口只能连接所属服务器".into());
        }
        _ => {}
    }
    match key.kind {
        DetachedKind::Terminal => match method {
            "terminal-list" | "terminal-open" | "terminal-read" | "terminal-write"
            | "terminal-resize" | "terminal-rename" | "terminal-close" => {
                if args.first().and_then(Value::as_str) == Some(key.profile_id.as_str()) {
                    Ok(())
                } else {
                    Err("独立终端窗口只能访问所属服务器".into())
                }
            }
            _ => Err("不允许在独立终端窗口调用该操作".into()),
        },
        DetachedKind::Files => match method {
            "files-dialog" | "files-drop-region" => Ok(()),
            "files-drag" => {
                let Some(sources) = args.first().and_then(Value::as_array) else {
                    return Err("拖放参数无效".into());
                };
                if sources.iter().all(|s| {
                    s.get("profileId").and_then(Value::as_str) == Some(key.profile_id.as_str())
                }) {
                    Ok(())
                } else {
                    Err("独立文件窗口只能拖出所属服务器的文件".into())
                }
            }
            "files" => {
                let action = args.first().and_then(Value::as_str).unwrap_or("");
                let payload = args.get(1).unwrap_or(&Value::Null);
                match action {
                    "transfers" | "control" => Ok(()),
                    "transfer" => {
                        if !payload.get("target").is_some_and(Value::is_object) {
                            return Err("文件传输参数无效".into());
                        }
                        let target_pid = payload["target"].get("profileId");
                        let target_ok = match target_pid {
                            None | Some(Value::Null) => true,
                            Some(Value::String(id)) => id == &key.profile_id,
                            Some(_) => false,
                        };
                        let sources = payload
                            .get("sources")
                            .and_then(Value::as_array)
                            .ok_or("文件传输参数无效")?;
                        let mut touches_owner =
                            target_pid.and_then(Value::as_str) == Some(key.profile_id.as_str());
                        let sources_ok = !sources.is_empty()
                            && sources.iter().all(|s| match s.get("profileId") {
                                None | Some(Value::Null) => true,
                                Some(Value::String(id)) if id == &key.profile_id => {
                                    touches_owner = true;
                                    true
                                }
                                _ => false,
                            });
                        if target_ok && sources_ok && touches_owner {
                            Ok(())
                        } else {
                            Err("独立文件窗口无权访问其他服务器的传输任务".into())
                        }
                    }
                    _ => {
                        if payload.get("profileId").and_then(Value::as_str)
                            == Some(key.profile_id.as_str())
                        {
                            Ok(())
                        } else {
                            Err("独立文件窗口只能访问所属服务器".into())
                        }
                    }
                }
            }
            _ => Err("不允许在独立文件窗口调用该操作".into()),
        },
        DetachedKind::Tasks => match method {
            "task-manager-sample" | "task-manager-prepare-stop" | "task-manager-stop" => {
                if args.first().and_then(Value::as_str) == Some(key.profile_id.as_str()) {
                    Ok(())
                } else {
                    Err("独立任务管理器窗口只能访问所属服务器".into())
                }
            }
            _ => Err("不允许在独立任务管理器窗口调用该操作".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_request_enforces_detached_scope_and_blocks_cross_profile_access() {
        assert!(authorize_request("main", None, "save-profile", &[]).is_ok());
        assert!(authorize_request("unknown", None, "initial", &[]).is_err());

        let term = DetachedKey {
            profile_id: "srv-a".into(),
            kind: DetachedKind::Terminal,
        };
        assert!(authorize_request("detached-terminal-1", Some(&term), "initial", &[]).is_ok());
        for kind in [DetachedKind::Terminal, DetachedKind::Tasks, DetachedKind::Files] {
            let key = DetachedKey { kind, profile_id: "srv-a".into() };
            let allowed = |method: &str, args: &[Value]| {
                authorize_request("detached-1", Some(&key), method, args).is_ok()
            };
            assert!(allowed("detached-state-snapshot", &[json!("srv-a")]));
            assert!(!allowed("detached-state-snapshot", &[json!("srv-b")]));
            assert!(!allowed("detached-state-snapshot", &[]));
            assert!(!allowed("state-snapshot", &[json!("srv-a")]));
        }
        assert!(authorize_request(
            "detached-terminal-1",
            Some(&term),
            "terminal-write",
            &[json!("srv-a"), json!("t1"), json!("aGVsbG8=")]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-terminal-1",
            Some(&term),
            "terminal-write",
            &[json!("srv-b"), json!("t1"), json!("aGVsbG8=")]
        )
        .is_err());
        assert!(authorize_request(
            "detached-terminal-1",
            Some(&term),
            "files",
            &[json!("list"), json!({"profileId": "srv-a"})]
        )
        .is_err());
        assert!(authorize_request("detached-terminal-1", Some(&term), "delete-profile", &[json!("srv-a")]).is_err());

        let files = DetachedKey {
            profile_id: "srv-a".into(),
            kind: DetachedKind::Files,
        };
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[json!("list"), json!({"profileId": "srv-a", "path": "."})]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[json!("list"), json!({"profileId": "srv-b", "path": "."})]
        )
        .is_err());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[
                json!("transfer"),
                json!({
                    "sources": [{"profileId": null, "path": "C:\\a.txt"}],
                    "target": {"profileId": "srv-a", "path": "/tmp"}
                })
            ]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[
                json!("transfer"),
                json!({
                    "sources": [{"profileId": null, "path": "C:\\a.txt"}],
                    "target": {"profileId": "srv-b", "path": "/tmp"}
                })
            ]
        )
        .is_err());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[
                json!("transfer"),
                json!({
                    "sources": [{"profileId": "srv-a", "path": "/a.txt"}],
                    "target": {"profileId": "srv-b", "path": "/tmp"}
                })
            ]
        )
        .is_err());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "files",
            &[
                json!("transfer"),
                json!({
                    "sources": [{"profileId": "srv-a", "path": "/a.txt"}],
                    "target": {"profileId": null, "path": "C:\\tmp"}
                })
            ]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-files-2",
            Some(&files),
            "terminal-open",
            &[json!("srv-a"), json!(80), json!(24)]
        )
        .is_err());
    }

    #[test]
    fn appearance_reads_are_shared_but_mutations_are_main_only() {
        assert!(authorize_request("unknown", None, "background-image", &[]).is_err());
        for kind in [DetachedKind::Terminal, DetachedKind::Files] {
            let key = DetachedKey {
                kind,
                profile_id: "srv-a".into(),
            };
            for method in ["initial", "background-image"] {
                assert!(authorize_request("detached-1", Some(&key), method, &[]).is_ok());
            }
            for method in [
                "set-skin",
                "pick-background-image",
                "staged-background-image",
                "commit-background-image",
                "discard-background-image",
                "clear-background-image",
                "set-background-opacity",
                "set-background-blur",
            ] {
                assert!(authorize_request("detached-1", Some(&key), method, &[]).is_err());
                assert!(authorize_request("main", None, method, &[]).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn closing_requires_positive_ack_and_valid_file_snapshot() {
        let (tx, rx) = oneshot::channel();
        assert!(!flush_confirmed(true, rx, Duration::ZERO).await);
        drop(tx);
        let (tx, rx) = oneshot::channel();
        drop(tx);
        assert!(!flush_confirmed(true, rx, FLUSH_TIMEOUT).await);
        let (tx, rx) = oneshot::channel();
        tx.send(true).unwrap();
        assert!(!flush_confirmed(false, rx, FLUSH_TIMEOUT).await);
        let manager = DetachedManager::new();
        let key = DetachedKey { profile_id: "p1".into(), kind: DetachedKind::Files };
        for invalid in [None, Some(Value::Null), Some(json!({}))] {
            let (tx, rx) = oneshot::channel();
            manager.pending_flushes.lock().unwrap().insert(
                "tok".into(), PendingFlush { label: "files".into(), tx },
            );
            assert!(manager.complete_flush("files", "tok", &key, invalid).is_err());
            assert!(!flush_confirmed(true, rx, FLUSH_TIMEOUT).await);
        }
        assert!(manager.peek_snapshot(&key).is_none());
    }

    #[tokio::test]
    async fn snapshots_and_flush_tokens_preserve_revisions_and_enforce_label_binding() {
        let manager = DetachedManager::new();
        let key = DetachedKey {
            profile_id: "p1".into(),
            kind: DetachedKind::Files,
        };
        let rev1 = manager
            .put_snapshot(&key, json!({"path": "/work", "tabs": [{"path": "/work/a.txt", "text": "edited", "saved": "orig"}]}))
            .unwrap()
            .unwrap();
        let peeked = manager.peek_snapshot(&key).unwrap();
        assert_eq!(peeked.revision, rev1);
        assert_eq!(peeked.snapshot["path"], "/work");
        // Peeking is non-destructive until commit matches revision.
        assert!(manager.peek_snapshot(&key).is_some());
        assert!(!manager.commit_snapshot(&key, rev1 + 99));
        assert!(manager.peek_snapshot(&key).is_some());
        assert!(manager.commit_snapshot(&key, rev1));
        assert!(manager.peek_snapshot(&key).is_none());

        // Stale token or mismatched caller window must fail without overwriting snapshot.
        let rev2 = manager
            .put_snapshot(&key, json!({"path": "/keep"}))
            .unwrap()
            .unwrap();
        let (tx, mut rx) = oneshot::channel();
        manager.pending_flushes.lock().unwrap().insert(
            "tok-1".into(),
            PendingFlush {
                label: "detached-files-1".into(),
                tx,
            },
        );
        assert!(manager
            .complete_flush(
                "detached-files-9",
                "tok-1",
                &key,
                Some(json!({"path": "/hijacked"}))
            )
            .is_err());
        assert_eq!(manager.peek_snapshot(&key).unwrap().revision, rev2);
        assert_eq!(manager.peek_snapshot(&key).unwrap().snapshot["path"], "/keep");
        assert!(rx.try_recv().is_err());

        manager
            .complete_flush(
                "detached-files-1",
                "tok-1",
                &key,
                Some(json!({"path": "/flushed", "tabs": []})),
            )
            .unwrap();
        assert_eq!(rx.await.unwrap(), true);
        // Duplicate/late token use after consumption must fail.
        assert!(manager
            .complete_flush(
                "detached-files-1",
                "tok-1",
                &key,
                Some(json!({"path": "/stale-overwrite"})),
            )
            .is_err());
        assert_eq!(manager.peek_snapshot(&key).unwrap().snapshot["path"], "/flushed");

        {
            let mut windows = manager.windows.lock().unwrap();
            let mut by_label = manager.by_label.lock().unwrap();
            windows.insert(key.clone(), "detached-files-2".into());
            by_label.insert("detached-files-1".into(), key.clone());
            by_label.insert("detached-files-2".into(), key.clone());
        }
        // Removing a stale label must not evict the newer label registered for the same key.
        manager.by_label.lock().unwrap().remove("detached-files-1");
        assert_eq!(
            manager.windows.lock().unwrap().get(&key).map(String::as_str),
            Some("detached-files-2")
        );
    }

    #[test]
    fn query_encoding_and_localized_titles_handle_special_ids() {
        assert_eq!(encode_query("id with space/1"), "id%20with%20space%2F1");
        assert_eq!(window_title("lion182", DetachedKind::Terminal, "zh"), "lion182 - 终端");
        assert_eq!(window_title("lion182", DetachedKind::Files, "en"), "lion182 - File manager");
        assert_eq!(window_title("lion182", DetachedKind::Tasks, "zh"), "lion182 - 任务管理器");
        assert_eq!(window_title("lion182", DetachedKind::Tasks, "en"), "lion182 - Task manager");
    }

    #[test]
    fn detached_tasks_window_enforces_owner_profile_and_method_allowlist() {
        let tasks = DetachedKey {
            profile_id: "srv-a".into(),
            kind: DetachedKind::Tasks,
        };
        assert!(authorize_request("detached-tasks-1", Some(&tasks), "initial", &[]).is_ok());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "task-manager-sample",
            &[json!("srv-a")]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "task-manager-prepare-stop",
            &[json!("srv-a"), json!(1234), json!("222")]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "task-manager-stop",
            &[json!("srv-a"), json!("tok"), json!("terminate")]
        )
        .is_ok());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "task-manager-sample",
            &[json!("srv-b")]
        )
        .is_err());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "terminal-open",
            &[json!("srv-a"), json!(80), json!(24)]
        )
        .is_err());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "files",
            &[json!("list"), json!({"profileId": "srv-a"})]
        )
        .is_err());
        assert!(authorize_request(
            "detached-tasks-1",
            Some(&tasks),
            "delete-profile",
            &[json!("srv-a")]
        )
        .is_err());
        assert_eq!(DetachedKind::parse("tasks").unwrap(), DetachedKind::Tasks);
    }
}
