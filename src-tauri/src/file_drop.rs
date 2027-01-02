//! Native drop acceptance follows the visible file tree, not the whole webview.
use crate::transfers::Location;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use tauri::{Emitter, EventTarget, Manager};

// Native uploads use the same batched transfer queue as the file picker.
// Keep a separate bound on OS-provided data before forwarding to the webview.
const MAX_DROP_PATHS: usize = 10_000;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    scale: f64,
    #[serde(default)]
    move_allowed: bool,
    #[serde(default)]
    move_rows: Vec<MoveRow>,
}
#[derive(Clone, Deserialize)]
struct MoveRow {
    top: f64,
    bottom: f64,
    allowed: bool,
}
#[derive(Default)]
struct DropRegions {
    active: HashSet<String>,
    regions: HashMap<String, Region>,
}
#[derive(Default)]
pub struct DropState {
    regions: Mutex<DropRegions>,
    remote: Mutex<Option<(usize, Vec<Location>)>>,
    #[cfg(windows)]
    handles: Mutex<HashMap<String, Vec<isize>>>,
}
impl DropState {
    pub(crate) fn mark_active(&self, label: &str) {
        self.regions.lock().unwrap().active.insert(label.to_owned());
    }
    pub(crate) fn mark_inactive(&self, label: &str) {
        let mut guard = self.regions.lock().unwrap();
        guard.active.remove(label);
        guard.regions.remove(label);
    }
    pub fn update(&self, label: &str, region: Option<Region>) -> Result<(), String> {
        if region.as_ref().is_some_and(|r| {
            ![r.left, r.top, r.right, r.bottom, r.scale]
                .iter()
                .all(|v| v.is_finite())
                || r.left < 0.0
                || r.top < 0.0
                || r.right < r.left
                || r.bottom < r.top
                || r.scale <= 0.0
                || r.scale > 8.0
                || r.move_rows.len() > 10_000
                || r.move_rows.iter().any(|row| {
                    !row.top.is_finite() || !row.bottom.is_finite() || row.top > row.bottom
                })
        }) {
            return Err("拖放区域无效".into());
        }
        let mut guard = self.regions.lock().unwrap();
        if let Some(region) = region {
            if !guard.active.contains(label) {
                return Ok(());
            }
            guard.regions.insert(label.to_owned(), region);
        } else {
            guard.regions.remove(label);
        }
        Ok(())
    }
    fn accepts(&self, label: &str, x: f64, y: f64) -> bool {
        self.regions
            .lock()
            .unwrap()
            .regions
            .get(label)
            .is_some_and(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
    }
    fn accepts_remote(&self, label: &str, x: f64, y: f64) -> bool {
        self.regions.lock().unwrap().regions.get(label).is_some_and(|r| {
            x >= r.left
                && x < r.right
                && y >= r.top
                && y < r.bottom
                && r.move_rows
                    .iter()
                    .find(|row| y >= row.top && y < row.bottom)
                    .map(|row| row.allowed)
                    .unwrap_or(r.move_allowed)
        })
    }
    pub fn begin_remote(self: &Arc<Self>, identity: usize, sources: Vec<Location>) -> RemoteDrag {
        *self.remote.lock().unwrap() = Some((identity, sources));
        RemoteDrag {
            state: self.clone(),
            identity,
        }
    }
    fn remote_sources(&self, identity: usize) -> Option<Vec<Location>> {
        self.remote
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(id, _)| *id == identity)
            .map(|(_, sources)| sources.clone())
    }
    #[cfg(windows)]
    fn scale(&self, label: &str) -> f64 {
        self.regions
            .lock()
            .unwrap()
            .regions
            .get(label)
            .map(|r| r.scale)
            .unwrap_or(1.0)
    }
}
pub struct RemoteDrag {
    state: Arc<DropState>,
    identity: usize,
}
impl Drop for RemoteDrag {
    fn drop(&mut self) {
        let mut remote = self.state.remote.lock().unwrap();
        if remote.as_ref().is_some_and(|(id, _)| *id == self.identity) {
            remote.take();
        }
    }
}
fn emit_remote(window: &tauri::WebviewWindow, kind: &str, x: f64, y: f64, sources: Vec<Location>) {
    let label = window.label();
    let sources: Vec<_> = sources.iter().map(Location::public).collect();
    let _ = window.emit_to(
        EventTarget::webview_window(label),
        "lion:file-drop",
        json!({"type":kind,"x":x,"y":y,"paths":[],"sources":sources,"logical":true,"windowLabel":label}),
    );
}
fn emit(window: &tauri::WebviewWindow, kind: &str, x: f64, y: f64, paths: Vec<std::path::PathBuf>) {
    let label = window.label();
    let _ = window.emit_to(
        EventTarget::webview_window(label),
        "lion:file-drop",
        json!({"type":kind,"x":x,"y":y,"paths":paths,"logical":true,"windowLabel":label}),
    );
}
fn ensure_drop_state(app: &tauri::AppHandle) -> Arc<DropState> {
    if let Some(existing) = app.try_state::<Arc<DropState>>() {
        existing.inner().clone()
    } else {
        let created = Arc::new(DropState::default());
        app.manage(created.clone());
        created
    }
}
pub fn install(window: &tauri::WebviewWindow) -> Result<(), String> {
    let state = ensure_drop_state(window.app_handle());
    #[cfg(windows)]
    let result = windows::install(window, state.clone());
    #[cfg(target_os = "linux")]
    let result = linux::install(window, state.clone());
    #[cfg(target_os = "macos")]
    let result = macos::install(window, state.clone());
    if result.is_ok() {
        state.mark_active(window.label());
    }
    result
}
pub async fn install_on_ui_thread(window: &tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let target = window.clone();
        window
            .run_on_main_thread(move || {
                let _ = tx.send(install(&target));
            })
            .map_err(|error| error.to_string())?;
        return rx
            .await
            .map_err(|_| "文件拖放初始化被中断".to_owned())?;
    }
    #[cfg(not(windows))]
    {
        install(window)
    }
}
pub async fn uninstall_on_ui_thread(window: &tauri::WebviewWindow) {
    let app = window.app_handle();
    let Some(state) = app.try_state::<Arc<DropState>>() else {
        return;
    };
    let label = window.label().to_owned();
    state.mark_inactive(&label);
    #[cfg(windows)]
    {
        let state = state.inner().clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        if window
            .run_on_main_thread(move || {
                windows::uninstall(&state, &label);
                let _ = tx.send(());
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::uninstall_label(&label);
    }
}
pub fn uninstall(window: &tauri::Window) {
    if let Some(state) = window.app_handle().try_state::<Arc<DropState>>() {
        state.mark_inactive(window.label());
        #[cfg(windows)]
        windows::uninstall(&state, window.label());
        #[cfg(target_os = "macos")]
        macos::uninstall(window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_visible_tree_accepts_drops() {
        let state = DropState::default();
        state.mark_active("main");
        assert!(!state.accepts("main", 20.0, 20.0));
        state
            .update(
                "main",
                Some(Region {
                    left: 10.0,
                    top: 20.0,
                    right: 310.0,
                    bottom: 800.0,
                    scale: 1.5,
                    move_allowed: false,
                    move_rows: Vec::new(),
                }),
            )
            .unwrap();
        assert!(state.accepts("main", 10.0, 20.0));
        assert!(!state.accepts("detached-files-1", 10.0, 20.0));
        assert!(!state.accepts("main", 310.0, 21.0));
        assert!(!state.accepts("main", 100.0, 19.0));
        assert!(!state.accepts("main", 100.0, 800.0));
        state.update("main", None).unwrap();
        assert!(!state.accepts("main", 20.0, 30.0));
    }
    #[test]
    fn returning_remote_drag_keeps_identity_and_only_accepts_valid_move_rows() {
        let state = Arc::new(DropState::default());
        state.mark_active("main");
        state.update("main", Some(serde_json::from_value(json!({
            "left":10,"top":20,"right":310,"bottom":800,"scale":1,
            "moveAllowed":false,
            "moveRows":[{"top":40,"bottom":70,"allowed":true},{"top":70,"bottom":100,"allowed":false}]
        })).unwrap())).unwrap();
        let source = Location {
            profile_id: Some("server".into()),
            file_target: None,
            path: "/home/tester/A".into(),
        };
        let drag = state.begin_remote(42, vec![source]);
        assert!(state.remote_sources(41).is_none());
        assert_eq!(state.remote_sources(42).unwrap()[0].path, "/home/tester/A");
        assert!(!state.accepts_remote("main", 400.0, 50.0)); // Outside: the OS can download.
        assert!(state.accepts_remote("main", 100.0, 50.0)); // Back over another folder: move.
        assert!(!state.accepts_remote("main", 100.0, 80.0)); // Source/self/descendants are rejected.
        assert!(!state.accepts_remote("main", 100.0, 110.0)); // Moving to the same parent is rejected.
        assert!(state.accepts("main", 100.0, 110.0)); // External uploads still accept tree whitespace.
        assert_eq!(state.remote_sources(42).unwrap().len(), 1);
        state.update("main", None).unwrap();
        assert!(!state.accepts_remote("main", 100.0, 50.0));
        drop(drag);
        assert!(state.remote_sources(42).is_none());
    }
    #[test]
    fn detached_windows_keep_isolated_drop_regions() {
        let state = DropState::default();
        state.mark_active("main");
        state.mark_active("detached-files-1");
        state
            .update("main", Some(serde_json::from_value(json!({"left":10,"top":10,"right":100,"bottom":100,"scale":1})).unwrap()))
            .unwrap();
        state
            .update("detached-files-1", Some(serde_json::from_value(json!({"left":200,"top":20,"right":400,"bottom":200,"scale":2})).unwrap()))
            .unwrap();
        assert!(state.accepts("main", 50.0, 50.0));
        assert!(!state.accepts("detached-files-1", 50.0, 50.0));
        assert!(state.accepts("detached-files-1", 250.0, 50.0));
        assert!(!state.accepts("main", 250.0, 50.0));
        state.update("detached-files-1", None).unwrap();
        assert!(state.accepts("main", 50.0, 50.0));
        assert!(!state.accepts("detached-files-1", 250.0, 50.0));
    }
    #[test]
    fn inactive_window_updates_are_ignored_after_uninstall() {
        let state = DropState::default();
        state.mark_active("detached-files-9");
        state
            .update("detached-files-9", Some(serde_json::from_value(json!({"left":0,"top":0,"right":100,"bottom":100,"scale":1})).unwrap()))
            .unwrap();
        assert!(state.accepts("detached-files-9", 50.0, 50.0));
        state.mark_inactive("detached-files-9");
        assert!(!state.accepts("detached-files-9", 50.0, 50.0));
        state
            .update("detached-files-9", Some(serde_json::from_value(json!({"left":0,"top":0,"right":100,"bottom":100,"scale":1})).unwrap()))
            .unwrap();
        assert!(!state.accepts("detached-files-9", 50.0, 50.0));
    }
}
