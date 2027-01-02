mod connection_test;
mod ssh_sync;
pub(crate) mod state_events;

use state_events::{Change, StateEvents};

use crate::{
    locale, model,
    monitor::Monitor,
    ssh::{self, Connection, HostDecision},
    store::Store,
    task_manager::TaskManager,
    terminal::TerminalManager,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, EventTarget, Manager};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

type Sink = Arc<dyn Fn(&str, Value) + Send + Sync>;
type Reply = Result<Value, String>;

pub const PUBLIC_METHODS: &[&str] = &[
    "files",
    "initial",
    "state-snapshot",
    "detached-state-snapshot",
    "get-ssh-config-settings",
    "preview-ssh-config-path",
    "set-ssh-config-path",
    "list-ssh-config-hosts",
    "set-gpu-scope",
    "set-theme",
    "set-skin",
    "commit-background-image",
    "discard-background-image",
    "clear-background-image",
    "set-background-opacity",
    "set-background-blur",
    "set-language",
    "save-profile",
    "delete-profile",
    "reorder-profiles",
    "connect",
    "test-connection",
    "cancel-test-connection",
    "disconnect",
    "refresh-gpu",
    "prepare-gpu-process-stop",
    "stop-gpu-process",
    "refresh-slurm",
    "refresh-storage",
    "task-manager-sample",
    "task-manager-prepare-stop",
    "task-manager-stop",
    "terminal-list",
    "terminal-open",
    "terminal-read",
    "terminal-write",
    "terminal-resize",
    "terminal-rename",
    "terminal-close",
    "prepare-job-cancel",
    "cancel-job",
    "read-job-log",
    "read-job-resources",
    "prepare-tmp-cleanup",
    "cleanup-tmp",
    "set-slurm-scope",
    "update-gpu",
    "set-tunnel",
    "restart-tunnel",
    "trust-host",
];

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn system_theme(fallback: &str) -> String {
    #[cfg(windows)]
    {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        if let Ok(value) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
            .and_then(|key| key.get_value::<u32, _>("AppsUseLightTheme"))
        {
            return if value == 0 { "dark" } else { "light" }.into();
        }
    }
    fallback.into()
}

pub fn data_directory() -> Result<PathBuf, String> {
    let explicit = std::env::var_os("LION_DATA_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let executable = if cfg!(windows) && !cfg!(debug_assertions) && explicit.is_none() {
        Some(std::env::current_exe().map_err(|error| error.to_string())?)
    } else {
        None
    };
    #[cfg(windows)]
    let platform_base: Option<PathBuf> = None;
    #[cfg(not(windows))]
    let platform_base = dirs::data_dir();
    let directory = select_data_directory(
        explicit,
        cfg!(windows),
        cfg!(debug_assertions),
        Path::new(env!("CARGO_MANIFEST_DIR")),
        executable.as_deref(),
        platform_base.as_deref(),
    )?;
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir_all(&directory);
    created.map_err(|error| format!("无法创建数据目录 {}：{error}", directory.display()))?;
    directory.canonicalize().map_err(|e| e.to_string())
}

fn select_data_directory(
    explicit: Option<PathBuf>,
    windows: bool,
    development: bool,
    manifest: &Path,
    executable: Option<&Path>,
    platform_base: Option<&Path>,
) -> Result<PathBuf, String> {
    // Keep the existing override semantics, including relative paths resolved
    // against the process working directory by the final canonicalize call.
    if let Some(directory) = explicit {
        return Ok(directory);
    }
    if windows {
        let parent = if development {
            manifest.parent()
        } else {
            executable.and_then(Path::parent)
        };
        return parent
            .map(|parent| parent.join("data"))
            .ok_or_else(|| "无法确定应用程序目录".into());
    }
    // macOS app bundles and Linux AppImage mounts may be read-only. dirs uses
    // Application Support on macOS and the XDG data directory on Linux.
    platform_base
        .map(|base| base.join("tools.lion.ssh"))
        .ok_or_else(|| "无法确定用户数据目录，请通过 LION_DATA_DIR 指定可写目录".into())
}

struct Device {
    id: String,
    session_id: uuid::Uuid,
    profile: Mutex<Value>,
    secrets: Mutex<Value>,
    desired: AtomicBool,
    cancel: CancellationToken,
    trust: Mutex<Option<ssh::TrustSender>>,
    connection: Mutex<Option<Arc<Connection>>>,
    monitor: Mutex<Option<Arc<Monitor>>>,
    task_manager: Mutex<Option<Arc<TaskManager>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

pub struct Service {
    directory: PathBuf,
    store: AsyncMutex<Option<Store>>,
    states: Mutex<HashMap<String, Value>>,
    state_events: Mutex<StateEvents>,
    devices: Mutex<HashMap<String, Arc<Device>>>,
    secrets: Mutex<HashMap<String, Value>>,
    host_keys: Mutex<HashMap<String, Value>>,
    operations: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    startup_restored: AsyncMutex<bool>,
    connection_tests: Mutex<HashMap<String, connection_test::ConnectionTest>>,
    cancelled_connection_tests: Mutex<Vec<(String, std::time::Instant)>>,
    terminals: TerminalManager,
    pub files: Arc<crate::files::FileManager>,
    theme: Mutex<String>,
    theme_preference: Mutex<Option<String>>,
    system_language: &'static str,
    language_preference: Mutex<String>,
    sink: Sink,
    pub quitting: AtomicBool,
    pub finished: AtomicBool,
    pub tray_available: AtomicBool,
    pub editors_used: AtomicBool,
}

fn argument<'a>(args: &'a [Value], index: usize, label: &str) -> Result<&'a Value, String> {
    args.get(index).ok_or_else(|| format!("缺少{label}"))
}
fn string_argument<'a>(args: &'a [Value], index: usize, label: &str) -> Result<&'a str, String> {
    argument(args, index, label)?
        .as_str()
        .ok_or_else(|| format!("{label}格式不正确"))
}
// A config edit must not send cached or draft credentials to a different login.
fn same_connection(a: &Value, b: &Value) -> bool {
    model::same_login(a, b)
        && ["strictHostKeyChecking", "userKnownHostsFile", "jumpHosts"]
            .iter()
            .all(|k| a[k] == b[k])
}
fn same_route_logins(before: &Value, after: &Value) -> bool {
    if !model::same_login(before, after) {
        return false;
    }
    let left = model::jump_hosts(before);
    let right = model::jump_hosts(after);
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| a["id"] == b["id"] && model::same_login(a, b))
}
fn has_secret_values(clean: &Value) -> bool {
    clean["password"].as_str().is_some_and(|s| !s.is_empty())
        || clean["passphrase"].as_str().is_some_and(|s| !s.is_empty())
        || clean["jumpHosts"].as_object().is_some_and(|hops| {
            hops.values().any(|hop| {
                hop["password"].as_str().is_some_and(|s| !s.is_empty())
                    || hop["passphrase"].as_str().is_some_and(|s| !s.is_empty())
            })
        })
}
fn matching_secrets(before: &Value, after: &Value, secrets: &Value) -> Value {
    if !secrets.is_object() {
        return secrets.clone();
    }
    let mut result = if model::same_login(before, after) {
        secrets.clone()
    } else {
        json!({})
    };
    result.as_object_mut().unwrap().remove("jumpHosts");
    for hop in model::jump_hosts(after) {
        let id = hop["id"].as_str().unwrap_or("");
        if !secrets["jumpHosts"][id].is_null()
            && model::jump_hosts(before)
                .iter()
                .any(|old| old["id"] == id && model::same_login(old, hop))
        {
            result["jumpHosts"][id] = secrets["jumpHosts"][id].clone();
        }
    }
    result
}
fn clean_secrets(input: Option<&Value>) -> Reply {
    let mut result = json!({});
    if let Some(input) = input.filter(|v| !v.is_null()) {
        let object = input.as_object().ok_or("凭据格式不正确")?;
        if let Some(hops) = object.get("jumpHosts").filter(|v| !v.is_null()) {
            let hops = hops.as_object().ok_or("跳板机凭据格式不正确")?;
            let mut clean = serde_json::Map::new();
            for (id, secret) in hops {
                if id.len() > 400 || !secret.is_object() || secret.get("jumpHosts").is_some() {
                    return Err("跳板机凭据格式不正确".into());
                }
                clean.insert(id.clone(), clean_secrets(Some(secret))?);
            }
            result["jumpHosts"] = Value::Object(clean);
        }
        for key in ["password", "passphrase"] {
            if let Some(value) = object.get(key) {
                let value = value.as_str().ok_or("凭据格式不正确")?;
                if value.encode_utf16().count() > 4096 {
                    return Err("凭据内容过长".into());
                }
                if !value.is_empty() {
                    result[key] = json!(value);
                }
            }
        }
    }
    Ok(result)
}
fn merge(target: &mut Value, values: &Value) {
    if let (Some(target), Some(values)) = (target.as_object_mut(), values.as_object()) {
        for (key, value) in values {
            if key == "jumpHosts" {
                if let (Some(target), Some(hops)) = (
                    target
                        .entry(key.clone())
                        .or_insert(json!({}))
                        .as_object_mut(),
                    value.as_object(),
                ) {
                    for (id, secret) in hops {
                        merge(target.entry(id.clone()).or_insert(json!({})), secret);
                    }
                }
            } else {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

impl Service {
    pub fn spawn(app: &AppHandle, directory: &Path, resolved: &str) -> Result<Arc<Self>, String> {
        let app = app.clone();
        let sink: Sink = Arc::new(move |event, payload| {
            if event == "lion:theme" {
                apply_theme(&app, &payload);
            } else if event == "lion:language" {
                crate::apply_language(&app, &payload);
            }
            if let Some(detached) = app.try_state::<Arc<crate::detached::DetachedManager>>() {
                if event == "lion:profile-updated" {
                    detached.emit_profile_updated(&app, &payload)
                }
                detached.emit_scoped(&app, event, payload);
            } else {
                let _ = app.emit_to(EventTarget::webview_window("main"), event, payload);
            }
        });
        Ok(Self::open_with_events(
            directory.to_path_buf(),
            resolved,
            sink,
            true,
        ))
    }

    pub fn open(directory: PathBuf, resolved: &str, sink: Sink) -> Arc<Self> {
        // Pipe clients use the original full snapshots unless testing the desktop protocol.
        let incremental = std::env::var("LION_TEST_STATE_PATCHES").as_deref() == Ok("1");
        Self::open_with_events(directory, resolved, sink, incremental)
    }

    fn open_with_events(
        directory: PathBuf,
        resolved: &str,
        sink: Sink,
        incremental: bool,
    ) -> Arc<Self> {
        let store = Store::open(directory.clone()).ok();
        let language_preference = store
            .as_ref()
            .and_then(|store| store.settings["language"].as_str())
            .unwrap_or("system")
            .to_owned();
        let states = store
            .as_ref()
            .map(|store| {
                store
                    .profiles
                    .iter()
                    .filter_map(|profile| {
                        Some((
                            profile["id"].as_str()?.to_string(),
                            state_events::initial(profile),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let transfers_path = directory.join("transfers.json");
        Arc::new(Self {
            directory,
            store: AsyncMutex::new(store),
            states: Mutex::new(states),
            state_events: Mutex::new(StateEvents::new(incremental)),
            devices: Mutex::new(HashMap::new()),
            secrets: Mutex::new(HashMap::new()),
            host_keys: Mutex::new(HashMap::new()),
            operations: Mutex::new(HashMap::new()),
            startup_restored: AsyncMutex::new(false),
            connection_tests: Mutex::new(HashMap::new()),
            cancelled_connection_tests: Mutex::new(Vec::new()),
            terminals: TerminalManager::new(),
            files: crate::files::FileManager::new(Some(transfers_path)),
            theme: Mutex::new(resolved.into()),
            theme_preference: Mutex::new(None),
            system_language: locale::system_language(),
            language_preference: Mutex::new(language_preference),
            sink,
            quitting: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            tray_available: AtomicBool::new(false),
            editors_used: AtomicBool::new(false),
        })
    }

    async fn ensure_store(&self) -> Result<(), String> {
        let mut guard = self.store.lock().await;
        if guard.is_none() {
            let store = Store::open(self.directory.clone())?;
            *self.language_preference.lock().unwrap() = store.settings["language"]
                .as_str()
                .unwrap_or("system")
                .into();
            let mut states = self.states.lock().unwrap();
            for profile in &store.profiles {
                if let Some(id) = profile["id"].as_str() {
                    states.insert(id.into(), state_events::initial(profile));
                }
            }
            *guard = Some(store);
        }
        Ok(())
    }
    fn pin(self: &Arc<Self>) -> ssh::PinHost {
        let service = Arc::downgrade(self);
        Arc::new(move |endpoint, fingerprint| {
            let service = service.clone();
            Box::pin(async move {
                let owner = service.upgrade().ok_or("连接已关闭")?;
                let mut guard = owner.store.lock().await;
                let store = guard.as_mut().unwrap();
                let known = store.fingerprints(&endpoint)?;
                if known.is_empty() {
                    store.trust(&endpoint, &fingerprint)
                } else if known.contains(&fingerprint) {
                    Ok(())
                } else {
                    Err("已拒绝未知或变更的服务器指纹".into())
                }
            })
        })
    }
    async fn sync_one(&self, id: &str, worker: bool) -> Reply {
        self.sync_from(id, worker, None).await
    }
    async fn sync_all(&self) -> Value {
        let (settings, ids) = {
            let store = self.store.lock().await;
            let store = store.as_ref().unwrap();
            let ids = store.profiles.iter()
                .filter(|p| p["syncWithSshConfig"] == true)
                .map(|p| p["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            (store.settings.clone(), ids)
        };
        // Parse Include files once per explicit sync, outside the store lock.
        let config = crate::ssh_config::Config::load(&crate::ssh_config::path(&settings));
        for id in ids {
            let lock = self.operation_lock(&id);
            let _guard = lock.lock().await;
            match &config {
                Ok(config) => {
                    if let Err(e) = self.sync_from(&id, false, Some(config)).await {
                        self.event(&id, "warning", &e);
                    }
                }
                Err(error) => self.event(&id, "warning", error),
            }
        }
        crate::ssh_config::settings_from(&settings, &config)
    }
    async fn profile(&self, id: &str) -> Reply {
        self.store
            .lock()
            .await
            .as_ref()
            .ok_or("配置未就绪")?
            .get(id)
    }

    pub fn file_connection(&self, id: &str) -> Result<Arc<Connection>, String> {
        let device = self.connected(id)?;
        let connection = device
            .connection
            .lock()
            .unwrap()
            .clone()
            .ok_or("请先连接设备")?;
        if connection.is_closed() {
            return Err("SSH 连接已关闭".into());
        }
        Ok(connection)
    }

    pub fn file_event(&self, payload: Value) {
        (self.sink)("lion:files", payload);
    }

    fn operation_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        self.operations
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    async fn restore_connections(self: &Arc<Self>) -> Value {
        let mut restored = self.startup_restored.lock().await;
        if *restored {
            let settings = self.store.lock().await.as_ref().unwrap().settings.clone();
            return crate::ssh_config::settings(&settings);
        }
        let config = self.sync_all().await;
        // Run after the UI subscribes and asks for its initial snapshot, so any
        // credential errors or new host-key confirmations remain visible.
        let ids = self
            .store
            .lock()
            .await
            .as_ref()
            .unwrap()
            .connected_profile_ids();
        for id in ids {
            let lock = self.operation_lock(&id);
            let _operation = lock.lock().await;
            if self.quitting.load(Ordering::SeqCst) {
                break;
            }
            // Recheck after acquiring the operation lock: an earlier manual
            // disconnect or profile edit may have changed restore eligibility.
            let eligible = {
                let store = self.store.lock().await;
                let store = store.as_ref().unwrap();
                store.connected_profile_ids().contains(&id)
                    && store.get(&id).is_ok_and(|profile| {
                        profile["authType"] != "password"
                            || store.read_secret(&id).map_or(true, |secret| {
                                secret["password"]
                                    .as_str()
                                    .is_some_and(|password| !password.is_empty())
                            })
                    })
            };
            // Saved but unreadable credentials still reach the normal error
            // reporting path; accounts without a saved password stay offline.
            if !eligible {
                continue;
            }
            if let Err(error) = self.start_connection(&id, None).await {
                self.status(&id, "error", Some(&error));
                self.event(&id, "warning", &error);
            }
        }
        *restored = true;
        config
    }

    async fn forget_connection(&self, id: &str) -> Result<(), String> {
        let mut store = self.store.lock().await;
        store.as_mut().unwrap().set_connection_state(id, false)?;
        // Share the store lock with successful authentication: a late success
        // cannot re-add a server after the user has explicitly disconnected it.
        if let Some(device) = self.devices.lock().unwrap().get(id) {
            device.desired.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn start_connection(
        self: &Arc<Self>,
        id: &str,
        supplied: Option<&Value>,
    ) -> Result<(), String> {
        let before = self.profile(id).await?;
        let profile = self.sync_one(id, false).await?;
        let existing = self.devices.lock().unwrap().get(id).cloned();
        if existing.is_some_and(|device| device.desired.load(Ordering::SeqCst)) {
            return Ok(());
        }
        let supplied = clean_secrets(supplied)?;
        if !same_route_logins(&before, &profile) && has_secret_values(&supplied) {
            return Err("SSH 配置已更新，请为新服务器重新输入凭据".into());
        }
        self.disconnect(id).await?;
        self.route_fingerprints(&profile).await?;
        let supplied = Some(matching_secrets(&before, &profile, &supplied));
        let secrets = self.credentials(&profile, supplied.as_ref()).await?;
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        let device = Arc::new(Device {
            session_id: uuid::Uuid::new_v4(),
            id: id.to_owned(),
            profile: Mutex::new(profile),
            secrets: Mutex::new(secrets),
            desired: AtomicBool::new(true),
            cancel: CancellationToken::new(),
            trust: Mutex::new(None),
            connection: Mutex::new(None),
            monitor: Mutex::new(None),
            task_manager: Mutex::new(None),
            task: Mutex::new(None),
        });
        self.devices
            .lock()
            .unwrap()
            .insert(id.to_owned(), device.clone());
        self.status(id, "connecting", None);
        let owner = self.clone();
        let worker = device.clone();
        *device.task.lock().unwrap() = Some(tokio::spawn(async move {
            owner.run_device(worker).await;
        }));
        Ok(())
    }
    fn update_state(&self, id: &str, kind: Change<'_>, change: impl FnOnce(&mut Value)) {
        // Sequence publication along with mutation. The sink never holds the state map lock.
        let mut events = self.state_events.lock().unwrap();
        let value = {
            let mut states = self.states.lock().unwrap();
            let Some(state) = states.get_mut(id) else {
                return;
            };
            change(state);
            events.encode(state, kind)
        };
        (self.sink)("lion:state", value);
    }
    fn status(&self, id: &str, status: &str, error: Option<&str>) {
        if status != "awaiting-trust" {
            self.host_keys.lock().unwrap().remove(id);
        }
        let reset = !matches!(status, "connected" | "awaiting-trust" | "connecting");
        self.update_state(id, Change::Status { reset }, |state| {
            state["status"] = json!(status);
            state["error"] = error.map(|v| json!(v)).unwrap_or(Value::Null);
            if reset {
                for kind in ["gpu", "slurm", "storage"] {
                    state[kind]["status"] = json!("unknown");
                    state[kind]["nextPollAt"] = Value::Null;
                }
            }
        });
    }
    fn event(&self, id: &str, level: &str, message: &str) {
        self.update_state(id, Change::Field("events"), |state| {
            let event = json!({"id":uuid::Uuid::new_v4().to_string(), "time":now(), "level":level, "message":message});
            if let Some(events) = state["events"].as_array_mut() {
                events.insert(0, event);
                events.truncate(100);
            }
        });
    }
    fn current(&self, device: &Arc<Device>) -> bool {
        self.devices
            .lock()
            .unwrap()
            .get(&device.id)
            .is_some_and(|current| Arc::ptr_eq(current, device))
            && device.desired.load(Ordering::SeqCst)
            && !self.quitting.load(Ordering::SeqCst)
    }
    fn receive(&self, device: &Arc<Device>, event: &str, payload: Value) {
        if !self.current(device) {
            return;
        }
        match event {
            "slurm-meta" => {
                self.update_state(&device.id, Change::SlurmMeta(&payload), |state| {
                    let jobs = state["slurm"]["jobs"].take();
                    state["slurm"] = payload.clone();
                    state["slurm"]["jobs"] = jobs;
                    if payload["status"] == "ready" {
                        crate::monitor::clear_slurm_gpu_indices(&mut state["slurm"]);
                    }
                })
            }
            "slurm-indices" => {
                self.update_state(&device.id, Change::SlurmIndices(&payload), |state| {
                    if state["slurm"]["scope"] != payload["scope"] {
                        return;
                    }
                    for update in payload["updates"].as_array().into_iter().flatten() {
                        let Some(index) = update["index"].as_u64() else { continue };
                        let Some(job) = state["slurm"]["jobs"].get_mut(index as usize) else {
                            continue;
                        };
                        if job["id"] == update["id"] && job["user"] == update["user"]
                            && job["cluster"] == update["cluster"]
                        {
                            job["gpuIndices"] = update["gpuIndices"].clone();
                        }
                    }
                })
            }
            "gpu" | "slurm" | "storage" => {
                self.update_state(&device.id, Change::Field(event), |state| {
                    state[event] = payload;
                })
            }
            "event" => self.event(
                &device.id,
                payload["level"].as_str().unwrap_or("info"),
                payload["message"].as_str().unwrap_or(""),
            ),
            "transport" => match payload["type"].as_str().unwrap_or("") {
                "status" => self.status(
                    &device.id,
                    payload["status"].as_str().unwrap_or("connecting"),
                    None,
                ),
                "host-key" => {
                    self.status(&device.id, "awaiting-trust", None);
                    let mut request = payload;
                    request["profileId"] = json!(device.id);
                    self.host_keys
                        .lock()
                        .unwrap()
                        .insert(device.id.clone(), request.clone());
                    (self.sink)("lion:host-key", request);
                }
                "tunnel" => self.update_state(&device.id, Change::Field("tunnels"), |state| {
                    let value = payload["state"].clone();
                    if let Some(tunnels) = state["tunnels"].as_array_mut() {
                        if let Some(old) = tunnels.iter_mut().find(|t| t["id"] == value["id"]) {
                            *old = value;
                        } else {
                            tunnels.push(value);
                        }
                    }
                }),
                "tunnels" => self.update_state(&device.id, Change::Field("tunnels"), |state| {
                    state["tunnels"] = payload["states"].clone();
                }),
                "event" => self.event(
                    &device.id,
                    payload["level"].as_str().unwrap_or("info"),
                    payload["message"].as_str().unwrap_or(""),
                ),
                _ => {}
            },
            _ => {}
        }
    }
    fn sink_for(self: &Arc<Self>, device: &Arc<Device>) -> Sink {
        let owner = Arc::downgrade(self);
        let device = Arc::downgrade(device);
        Arc::new(move |event, payload| {
            if let (Some(owner), Some(device)) = (owner.upgrade(), device.upgrade()) {
                owner.receive(&device, event, payload);
            }
        })
    }

    async fn run_device(self: Arc<Self>, device: Arc<Device>) {
        let mut attempt = 0u32;
        while self.current(&device) && !device.cancel.is_cancelled() {
            let lock = self.operation_lock(&device.id);
            let operation =
                tokio::select! {biased;_=device.cancel.cancelled()=>break,guard=lock.lock()=>guard};
            let attempt_data = async {
                let profile = self.sync_one(&device.id, true).await?;
                let trusted = self.route_fingerprints(&profile).await?;
                let secrets = self.credentials(&profile, None).await?;
                Ok::<_, String>((profile, secrets, trusted))
            }
            .await;
            let (profile, secrets, trusted) = match attempt_data {
                Ok(pair) => pair,
                Err(e) => {
                    self.status(&device.id, "error", Some(&e));
                    device.desired.store(false, Ordering::SeqCst);
                    break;
                }
            };
            *device.profile.lock().unwrap() = profile.clone();
            *device.secrets.lock().unwrap() = secrets.clone();

            drop(operation);
            let (sender, receiver) = ssh::trust_channel();
            *device.trust.lock().unwrap() = Some(sender);
            self.status(
                &device.id,
                if attempt == 0 {
                    "connecting"
                } else {
                    "reconnecting"
                },
                None,
            );
            let connection = tokio::select! { _ = device.cancel.cancelled() => break, result = Connection::connect_route(profile.clone(),secrets,trusted,self.sink_for(&device),receiver,Some(self.pin())) => result };
            let failure = match connection {
                Ok(connection) => {
                    let remembered = {
                        let mut store = self.store.lock().await;
                        self.current(&device).then(|| {
                            store
                                .as_mut()
                                .unwrap()
                                .set_connection_state(&device.id, true)
                        })
                    };
                    if remembered.is_none() || !self.current(&device) {
                        connection.close().await;
                        break;
                    }
                    if let Some(Err(error)) = remembered {
                        self.event(&device.id, "warning", &error);
                    }
                    *device.connection.lock().unwrap() = Some(connection.clone());
                    *device.task_manager.lock().unwrap() =
                        Some(TaskManager::new(connection.clone()));
                    *device.trust.lock().unwrap() = None;
                    self.status(&device.id, "connected", None);
                    self.files.transfers.cleanup_profile(&self, &device.id);
                    self.event(&device.id, "success", "SSH 连接已建立");
                    attempt = 0;
                    let current_profile = device.profile.lock().unwrap().clone();
                    let _ = connection
                        .update_tunnels(
                            current_profile["tunnels"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default(),
                        )
                        .await;
                    let monitor =
                        Monitor::new(current_profile, connection.clone(), self.sink_for(&device));
                    let scope = self
                        .states
                        .lock()
                        .unwrap()
                        .get(&device.id)
                        .and_then(|s| s["slurm"]["scope"].as_str())
                        .unwrap_or("mine")
                        .to_string();
                    if scope == "all" {
                        let _ = monitor.initialize_slurm_scope("all").await;
                    }
                    *device.monitor.lock().unwrap() = Some(monitor.clone());
                    monitor.start();
                    let reason = tokio::select! { _ = device.cancel.cancelled() => "连接已关闭".to_string(), reason = connection.closed() => reason };
                    if let Some(tm) = device.task_manager.lock().unwrap().take() {
                        tm.stop();
                    }
                    monitor.stop().await;
                    connection.close().await;
                    device.monitor.lock().unwrap().take();
                    device.connection.lock().unwrap().take();
                    self.files.invalidate(&device.id);
                    reason
                }
                Err(error) => error,
            };
            self.host_keys.lock().unwrap().remove(&device.id);
            device.trust.lock().unwrap().take();
            if !self.current(&device) || device.cancel.is_cancelled() {
                break;
            }
            self.event(&device.id, "warning", &failure);
            let terminal = [
                "认证失败",
                "私钥",
                "口令",
                "密码",
                "已拒绝",
                "指纹确认超时",
                "authentication",
                "Authentication",
                "key format",
            ]
            .iter()
            .any(|word| failure.contains(word));
            if device.profile.lock().unwrap()["autoReconnect"] == false || terminal {
                self.status(&device.id, "error", Some(&failure));
                device.desired.store(false, Ordering::SeqCst);
                break;
            }
            self.status(&device.id, "reconnecting", Some(&failure));
            let delay = (1000u64 * (1u64 << attempt.min(5))).min(30_000) + (now() % 400);
            attempt += 1;
            self.event(
                &device.id,
                "info",
                &format!("{} 秒后重新连接；隧道规则保留", delay.div_ceil(1000)),
            );
            tokio::select! { _ = device.cancel.cancelled() => break, _ = tokio::time::sleep(Duration::from_millis(delay)) => {} }
        }
    }

    async fn disconnect(&self, id: &str) -> Result<(), String> {
        self.host_keys.lock().unwrap().remove(id);
        let device = self.devices.lock().unwrap().remove(id);
        if let Some(device) = device {
            device.desired.store(false, Ordering::SeqCst);
            device.cancel.cancel();
            if let Some(tm) = device.task_manager.lock().unwrap().take() {
                tm.stop();
            }
            device.trust.lock().unwrap().take();
            let task = device.task.lock().unwrap().take();
            if let Some(mut task) = task {
                if tokio::time::timeout(Duration::from_secs(16), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                    let _ = task.await;
                }
            }
            let monitor = device.monitor.lock().unwrap().take();
            if let Some(monitor) = monitor {
                monitor.stop().await;
            }
            let connection = device.connection.lock().unwrap().take();
            if let Some(connection) = connection {
                connection.close().await;
            }
        }
        self.files.invalidate(id);
        self.status(id, "disconnected", None);
        self.update_state(id, Change::Field("tunnels"), |state| {
            if let Some(tunnels) = state["tunnels"].as_array_mut() {
                for tunnel in tunnels {
                    tunnel["status"] = json!("stopped");
                    tunnel["healthVerified"] = json!(false);
                }
            }
        });
        Ok(())
    }
    fn connected(&self, id: &str) -> Result<Arc<Device>, String> {
        let device = self
            .devices
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or("请先连接设备")?;
        if !device.desired.load(Ordering::SeqCst)
            || self
                .states
                .lock()
                .unwrap()
                .get(id)
                .is_none_or(|state| state["status"] != "connected")
        {
            return Err("请先连接设备".into());
        }
        Ok(device)
    }
    async fn credentials(&self, profile: &Value, supplied: Option<&Value>) -> Reply {
        self.route_credentials(profile, supplied, None, true).await
    }

    async fn route_credentials(
        &self,
        profile: &Value,
        supplied: Option<&Value>,
        target_hop: Option<&str>,
        cache_result: bool,
    ) -> Reply {
        let supplied = clean_secrets(supplied)?;
        let id = profile["id"].as_str().unwrap();
        let cached = self
            .secrets
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or(json!({}));
        let (saved_profile, saved) = {
            let guard = self.store.lock().await;
            let store = guard.as_ref().unwrap();
            (store.get(id).ok(), store.read_secret(id))
        };
        let mut result = json!({});
        for (index, endpoint) in model::connection_endpoints(profile).iter().enumerate() {
            let is_target = index == model::jump_hosts(profile).len();
            let credential_hop = if is_target {
                target_hop
            } else {
                endpoint["id"].as_str()
            };
            let select = |value: &Value| {
                credential_hop.map_or_else(|| value.clone(), |hop| value["jumpHosts"][hop].clone())
            };
            let old_endpoint = saved_profile.as_ref().and_then(|p| {
                credential_hop.map_or(Some(p), |hop| {
                    model::jump_hosts(p).iter().find(|h| h["id"] == hop)
                })
            });
            let reusable = old_endpoint.is_some_and(|old| model::same_login(old, endpoint));
            let cached = if reusable { select(&cached) } else { json!({}) };
            let supplied = select(&supplied);
            let relevant = if endpoint["authType"] == "password" {
                "password"
            } else {
                "passphrase"
            };
            let mut credential = if reusable {
                match &saved {
                    Ok(saved) => select(saved),
                    Err(error)
                        if supplied[relevant].as_str().unwrap_or("").is_empty()
                            && cached[relevant].as_str().unwrap_or("").is_empty() =>
                    {
                        return Err(error.clone())
                    }
                    Err(_) => json!({}),
                }
            } else {
                json!({})
            };
            if !credential.is_object() {
                credential = json!({});
            }
            merge(&mut credential, &cached);
            merge(&mut credential, &supplied);
            credential.as_object_mut().unwrap().remove("jumpHosts");
            let error = if relevant == "password"
                && credential["password"].as_str().unwrap_or("").is_empty()
            {
                Some("请先输入 SSH 密码")
            } else if endpoint["authType"] == "key"
                && !Path::new(&crate::ssh_config::expand(
                    endpoint["keyPath"].as_str().unwrap_or(""),
                ))
                .is_file()
            {
                Some("密钥文件不存在或无法读取，请检查路径")
            } else {
                None
            };
            if let Some(error) = error {
                return Err(
                    if model::jump_hosts(profile).is_empty() && target_hop.is_none() {
                        error.to_owned()
                    } else {
                        format!("{}：{error}", model::endpoint_label(profile, index))
                    },
                );
            }
            if is_target {
                merge(&mut result, &credential);
            } else {
                if result["jumpHosts"].is_null() {
                    result["jumpHosts"] = json!({});
                }
                result["jumpHosts"][endpoint["id"].as_str().unwrap()] = credential;
            }
        }
        if cache_result {
            self.secrets
                .lock()
                .unwrap()
                .insert(id.into(), result.clone());
        }
        Ok(result)
    }

    async fn route_fingerprints(&self, profile: &Value) -> Result<Vec<Vec<String>>, String> {
        let store = self.store.lock().await;
        model::connection_endpoints(profile)
            .iter()
            .map(|endpoint| store.as_ref().unwrap().fingerprints(endpoint))
            .collect()
    }
    async fn theme_state(&self) -> Value {
        let preference = self
            .store
            .lock()
            .await
            .as_ref()
            .map(|store| {
                store.settings["theme"]
                    .as_str()
                    .unwrap_or("system")
                    .to_string()
            })
            .unwrap_or("system".into());
        let resolved = if preference == "system" {
            self.theme.lock().unwrap().clone()
        } else {
            preference.clone()
        };
        json!({"preference":preference,"resolved":resolved})
    }

    pub fn resolved_language(&self) -> &'static str {
        locale::resolve(
            &self.language_preference.lock().unwrap(),
            self.system_language,
        )
    }

    pub fn data_dir(&self) -> &Path {
        &self.directory
    }

    pub fn theme_preference_value(&self) -> Option<String> {
        self.theme_preference.lock().unwrap().clone()
    }

    pub async fn profile_name(&self, id: &str) -> Result<String, String> {
        let profile = self.profile(id).await?;
        Ok(profile["name"].as_str().unwrap_or(id).to_owned())
    }

    pub async fn profile_names(&self) -> Result<HashMap<String, String>, String> {
        self.ensure_store().await?;
        let profiles = self
            .store
            .lock()
            .await
            .as_ref()
            .ok_or("设备配置尚未加载")?
            .public_profiles();
        let mut names = HashMap::new();
        for profile in profiles {
            if let (Some(id), Some(name)) = (profile["id"].as_str(), profile["name"].as_str()) {
                names.insert(id.to_owned(), name.to_owned());
            }
        }
        Ok(names)
    }

    pub fn language_state(&self) -> Value {
        let preference = self.language_preference.lock().unwrap().clone();
        json!({"resolved":locale::resolve(&preference, self.system_language), "preference":preference})
    }

    pub async fn stage_background(&self, path: PathBuf) -> Reply {
        let (extension, bytes) =
            tokio::task::spawn_blocking(move || crate::background::selected_image(&path))
                .await
                .map_err(|error| error.to_string())??;
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        self.ensure_store().await?;
        self.store
            .lock()
            .await
            .as_mut()
            .unwrap()
            .stage_background(extension, &bytes)
    }

    pub async fn background_image(&self, revision: u64) -> Result<Vec<u8>, String> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        self.ensure_store().await?;
        self.store
            .lock()
            .await
            .as_ref()
            .unwrap()
            .background_bytes(revision)
    }

    pub async fn staged_background_image(&self, token: uuid::Uuid) -> Result<Vec<u8>, String> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        self.ensure_store().await?;
        self.store
            .lock()
            .await
            .as_ref()
            .unwrap()
            .staged_background_bytes(token)
    }

    async fn update_appearance(
        &self,
        update: impl FnOnce(&mut Store) -> Result<(), String>,
    ) -> Reply {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        self.ensure_store().await?;
        let mut store = self.store.lock().await;
        let store = store.as_mut().unwrap();
        update(store)?;
        let appearance = store.appearance();
        (self.sink)("lion:appearance", appearance.clone());
        Ok(appearance)
    }

    /// A new tool window only reads its own live session. It must never trigger
    /// startup restoration or resync unrelated endpoints behind the user's back.
    pub async fn detached_initial(&self, id: &str) -> Reply {
        let (profiles, appearance) = {
            let guard = self.store.lock().await;
            let store = guard.as_ref().ok_or("配置未就绪")?;
            (store.public_profiles_for(Some(id)), store.appearance())
        };
        let states = self.states.lock().unwrap().get(id)
            .and_then(state_events::detached_state).into_iter().collect::<Vec<_>>();
        Ok(json!({
            "profiles": profiles, "states": states, "version": env!("CARGO_PKG_VERSION"),
            "theme": self.theme_state().await, "appearance": appearance, "language": self.language_state(),
            "shutdown": Value::Null, "pendingHostKeys": []
        }))
    }

    pub async fn request(self: &Arc<Self>, method: &str, args: Vec<Value>) -> Reply {
        if method == "files" {
            if self.quitting.load(Ordering::SeqCst) {
                return Err("应用正在关闭".into());
            }
            if args.len() != 2 {
                return Err("文件操作参数格式不正确".into());
            }
            return self
                .files
                .request(self, string_argument(&args, 0, "文件操作")?, &args[1])
                .await;
        }
        if method == "shutdown" {
            self.shutdown().await;
            return Ok(Value::Null);
        }
        if !PUBLIC_METHODS.contains(&method) && method != "native-theme" {
            return Err("不支持的应用操作".into());
        }
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        if args.len() > 4 {
            return Err("调用参数格式不正确".into());
        }
        self.ensure_store().await?;
        if matches!(method, "state-snapshot" | "detached-state-snapshot") {
            let states = self.states.lock().unwrap();
            if method == "state-snapshot" && args.is_empty() {
                // A cheap resume check, restricted to the main window.
                return Ok(Value::Object(
                    states.iter().map(|(id, state)| (id.clone(), state["revision"].clone())).collect()
                ));
            }
            let id = string_argument(&args, 0, "设备标识")?;
            let Some(state) = states.get(id) else {
                return Ok(Value::Null);
            };
            return Ok(if method == "detached-state-snapshot" {
                state_events::detached_state(state).unwrap_or(Value::Null)
            } else {
                state.clone()
            });
        }
        if method == "test-connection" {
            return self.test_connection(&args).await;
        }
        if method == "cancel-test-connection" {
            let id = string_argument(&args, 0, "测试标识")?;
            self.cancel_connection_test(id)?;
            return Ok(Value::Null);
        }
        if method == "trust-host" {
            return self.trust_connection_host(&args).await;
        }
        if matches!(method, "preview-ssh-config-path" | "set-ssh-config-path") {
            return self.configure_ssh(&args, method == "preview-ssh-config-path").await;
        }
        if matches!(
            method,
            "get-ssh-config-settings" | "list-ssh-config-hosts"
        ) {
            let settings = self.store.lock().await.as_ref().unwrap().settings.clone();
            let path = crate::ssh_config::path(&settings);
            return match method {
                "list-ssh-config-hosts" => Ok(crate::ssh_config::Config::load(&path)?.list()),
                _ => Ok(crate::ssh_config::settings(&settings)),
            };
        }
        if method == "initial" {
            let config = self.restore_connections().await;
            let (profiles, appearance) = {
                let store = self.store.lock().await;
                let store = store.as_ref().unwrap();
                (store.public_profiles(), store.appearance())
            };
            let states: Vec<_> = self.states.lock().unwrap().values().cloned().collect();
            let keys: Vec<_> = self.host_keys.lock().unwrap().values().cloned().collect();
            return Ok(
                json!({"sshConfig":config,"profiles":profiles,"states":states,"version":env!("CARGO_PKG_VERSION"),"theme":self.theme_state().await,"appearance":appearance,"language":self.language_state(),"shutdown":Value::Null,"pendingHostKeys":keys}),
            );
        }
        match (method, args.as_slice()) {
            ("set-skin", [Value::String(skin)]) => {
                return self.update_appearance(|store| store.set_skin(skin)).await;
            }
            ("set-background-opacity", [value]) => {
                let opacity = value
                    .as_i64()
                    .or_else(|| value.as_u64().map(|n| n.min(100) as i64))
                    .ok_or("背景不透明度必须为整数")?;
                return self
                    .update_appearance(|store| store.set_background_opacity(opacity))
                    .await;
            }
            ("set-background-blur", [value]) => {
                let blur = value
                    .as_i64()
                    .or_else(|| value.as_u64().map(|n| n.min(100) as i64))
                    .ok_or("背景模糊度必须为整数")?;
                return self
                    .update_appearance(|store| store.set_background_blur(blur))
                    .await;
            }
            ("clear-background-image", []) => {
                return self.update_appearance(Store::clear_background).await;
            }
            ("commit-background-image" | "discard-background-image", [Value::String(token)]) => {
                let token = uuid::Uuid::parse_str(token).map_err(|_| "外观设置参数无效")?;
                if method == "commit-background-image" {
                    return self
                        .update_appearance(|store| store.commit_background(token))
                        .await;
                }
                self.store
                    .lock()
                    .await
                    .as_mut()
                    .unwrap()
                    .discard_background(token);
                return Ok(Value::Null);
            }
            ("set-skin" | "set-background-opacity" | "set-background-blur" | "clear-background-image"
                | "commit-background-image" | "discard-background-image", _) => {
                return Err("外观设置参数无效".into());
            }
            _ => {}
        }
        if method == "set-language" {
            let preference = if args.len() == 1 {
                args[0]
                    .as_str()
                    .filter(|preference| locale::PREFERENCES.contains(preference))
            } else {
                None
            }
            .ok_or_else(|| {
                locale::text(
                    self.resolved_language(),
                    "请选择中文、English 或跟随系统",
                    "Choose Chinese, English, or Follow system",
                )
                .to_owned()
            })?;
            // Keep the store lock through the cached state/event update so concurrent
            // language requests cannot publish a preference older than the disk commit.
            let mut store = self.store.lock().await;
            store.as_mut().unwrap().set_language(preference)?;
            *self.language_preference.lock().unwrap() = preference.into();
            let language = self.language_state();
            (self.sink)("lion:language", language.clone());
            return Ok(language);
        }
        if method == "set-theme" || method == "native-theme" {
            let theme = string_argument(&args, 0, "主题")?;
            if method == "set-theme" {
                self.store.lock().await.as_mut().unwrap().set_theme(theme)?;
            } else {
                if !["light", "dark"].contains(&theme) {
                    return Err("系统主题格式不正确".into());
                }
                *self.theme.lock().unwrap() = theme.into();
            }
            let result = self.theme_state().await;
            (self.sink)("lion:theme", result.clone());
            return Ok(result);
        }
        if method == "save-profile" {
            let input = model::normalize_profile(argument(&args, 0, "设备配置")?)?;
            let supplied = args.get(1).filter(|v| !v.is_null());
            clean_secrets(supplied)?;
            let id = input["id"].as_str().unwrap().to_string();
            let lock = self
                .operations
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone();
            let _operation = lock.lock().await;
            if self.quitting.load(Ordering::SeqCst) {
                return Err("应用正在关闭".into());
            }
            let old = self.profile(&id).await.ok();
            let mut resolved = self.store.lock().await.as_ref().unwrap().synced(&input)?;
            if input["syncWithSshConfig"] == true && resolved["syncWithSshConfig"] != true {
                if let Some(saved) = old.as_ref().filter(|p| {
                    p["sshConfigAlias"] == input["sshConfigAlias"] || p["sshConfigAlias"].is_null()
                }) {
                    resolved = saved.clone();
                    for field in ["name", "gpu", "tunnels", "autoReconnect"] {
                        resolved[field] = input[field].clone()
                    }
                    resolved.as_object_mut().unwrap().remove("sshConfigAlias");
                    resolved["syncWithSshConfig"] = json!(false);
                }
            }
            let filtered = supplied.map(|v| matching_secrets(&input, &resolved, v));
            let supplied = filtered.as_ref();
            let clean = clean_secrets(supplied)?;
            let input = resolved;
            let changed = old
                .as_ref()
                .is_some_and(|old| !same_connection(old, &input));
            let endpoint_changed = old.as_ref().is_some_and(|old| {
                ["host", "port", "username"]
                    .iter()
                    .any(|key| old[key] != input[key])
            });
            if changed {
                self.forget_connection(&id).await?;
                self.disconnect(&id).await?;
            }
            let result = self
                .store
                .lock()
                .await
                .as_mut()
                .unwrap()
                .save(&input, supplied)?;
            let profile = self.profile(&id).await?;
            if changed || supplied.is_some() {
                let mut cache = self.secrets.lock().unwrap();
                if changed {
                    let previous = cache.remove(&id).unwrap_or(json!({}));
                    let mut retained = json!({});
                    if let Some(old) = old.as_ref() {
                        if model::same_login(old, &profile) {
                            retained = previous.clone();
                            retained.as_object_mut().unwrap().remove("jumpHosts");
                        }
                        for hop in model::jump_hosts(&profile) {
                            let key = hop["id"].as_str().unwrap();
                            if model::jump_hosts(old).iter().any(|prior| {
                                prior["id"] == hop["id"] && model::same_login(prior, hop)
                            }) && previous["jumpHosts"][key].is_object()
                            {
                                if retained["jumpHosts"].is_null() {
                                    retained["jumpHosts"] = json!({});
                                }
                                retained["jumpHosts"][key] = previous["jumpHosts"][key].clone();
                            }
                        }
                    }
                    cache.insert(id.clone(), retained);
                }
                merge(cache.entry(id.clone()).or_insert(json!({})), &clean);
            }
            let device = self.devices.lock().unwrap().get(&id).cloned();
            if let Some(device) = device {
                *device.profile.lock().unwrap() = profile.clone();
                if supplied.is_some() {
                    merge(&mut device.secrets.lock().unwrap(), &clean);
                }
                let connection = device.connection.lock().unwrap().clone();
                if let Some(connection) = connection {
                    connection
                        .update_tunnels(profile["tunnels"].as_array().cloned().unwrap_or_default())
                        .await?;
                }
                let monitor = device.monitor.lock().unwrap().clone();
                if let Some(monitor) = monitor {
                    monitor.update_gpu(profile["gpu"].clone()).await?;
                }
            } else {
                self.update_disconnected_profile(&profile, endpoint_changed);
            }
            return Ok(result);
        }
        if method == "reorder-profiles" {
            if args.len() != 1 {
                return Err("设备顺序参数无效".into());
            }
            let values = args[0].as_array().ok_or("设备顺序格式不正确")?;
            let mut ids = Vec::with_capacity(values.len());
            for value in values {
                ids.push(value.as_str().ok_or("设备顺序格式不正确")?.to_owned());
            }
            let profiles = self
                .store
                .lock()
                .await
                .as_mut()
                .unwrap()
                .reorder(&ids)?;
            return Ok(Value::Array(profiles));
        }
        let id = string_argument(&args, 0, "设备标识")?.to_string();
        self.profile(&id).await?;
        if method.starts_with("terminal-") {
            let expected = match method {
                "terminal-list" => 1,
                "terminal-read" if args.len() == 4 => 4,
                "terminal-open" | "terminal-read" | "terminal-write" | "terminal-rename" => 3,
                "terminal-resize" => 4,
                "terminal-close" => 2,
                _ => return Err("不支持的终端操作".into()),
            };
            if args.len() != expected {
                return Err("终端操作参数格式不正确".into());
            }
            let dimension = |index| {
                argument(&args, index, "终端尺寸")?
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(|| "终端尺寸格式不正确".to_string())
            };
            if method == "terminal-list" {
                return serde_json::to_value(self.terminals.list(&id)).map_err(|e| e.to_string());
            }
            if method == "terminal-open" {
                let cols = dimension(1)?;
                let rows = dimension(2)?;
                let lock = self
                    .operations
                    .lock()
                    .unwrap()
                    .entry(id.clone())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                    .clone();
                let _operation = lock.lock().await;
                if self.quitting.load(Ordering::SeqCst) {
                    return Err("应用正在关闭".into());
                }
                self.profile(&id).await?;
                let device = self.connected(&id)?;
                let connection = device
                    .connection
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("请先连接设备")?;
                return serde_json::to_value(
                    self.terminals.open(&id, connection, cols, rows).await?,
                )
                .map_err(|e| e.to_string());
            }
            let terminal_id = string_argument(&args, 1, "终端标识")?;
            return match method {
                "terminal-read" => {
                    let cursor = argument(&args, 2, "读取位置")?
                        .as_u64()
                        .ok_or("终端读取位置格式不正确")?;
                    let read = if let Some(wait) = args.get(3) {
                        let ms = wait.as_u64().ok_or("终端操作参数格式不正确")?;
                        self.terminals.read_wait(&id, terminal_id, cursor, ms).await?
                    } else {
                        self.terminals.read(&id, terminal_id, cursor)?
                    };
                    serde_json::to_value(read).map_err(|e| e.to_string())
                }
                "terminal-write" => {
                    self.terminals
                        .write(&id, terminal_id, string_argument(&args, 2, "终端输入")?)
                        .await?;
                    Ok(Value::Null)
                }
                "terminal-resize" => {
                    self.terminals
                        .resize(&id, terminal_id, dimension(2)?, dimension(3)?)
                        .await?;
                    Ok(Value::Null)
                }
                "terminal-rename" => serde_json::to_value(self.terminals.rename(
                    &id,
                    terminal_id,
                    string_argument(&args, 2, "终端备注")?,
                )?)
                .map_err(|e| e.to_string()),
                "terminal-close" => {
                    self.terminals.close(&id, terminal_id).await?;
                    Ok(Value::Null)
                }
                _ => Err("不支持的终端操作".into()),
            };
        }
        // Read-only queries and confirmations may execute while one another is
        // awaiting a remote response; lifecycle/config changes are serialized.
        match method {
            "task-manager-sample" | "task-manager-prepare-stop" | "task-manager-stop" => {
                let expected = match method {
                    "task-manager-sample" => 1,
                    "task-manager-prepare-stop" | "task-manager-stop" => 3,
                    _ => return Err("不支持的任务管理器操作".into()),
                };
                if args.len() != expected {
                    return Err("任务管理器操作参数格式不正确".into());
                }
                let device = self.connected(&id)?;
                let tm = device
                    .task_manager
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("任务管理器尚未就绪，请稍后重试")?;
                return match method {
                    "task-manager-sample" => tm.sample().await,
                    "task-manager-prepare-stop" => {
                        tm.prepare_stop(
                            argument(&args, 1, "进程编号")?,
                            string_argument(&args, 2, "进程启动时间")?,
                        )
                        .await
                    }
                    "task-manager-stop" => {
                        let token = string_argument(&args, 1, "结束确认凭证")?;
                        let mode = string_argument(&args, 2, "结束进程方式")?;
                        tm.stop_process(token, mode).await
                    }
                    _ => Err("不支持的任务管理器操作".into()),
                };
            }
            "refresh-gpu"
            | "prepare-gpu-process-stop"
            | "stop-gpu-process"
            | "refresh-slurm"
            | "refresh-storage"
            | "set-slurm-scope"
            | "prepare-job-cancel"
            | "cancel-job"
            | "read-job-log"
            | "read-job-resources"
            | "prepare-tmp-cleanup"
            | "cleanup-tmp" => {
                let device = self.connected(&id)?;
                let monitor = device
                    .monitor
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("监测服务尚未就绪，请稍后重试")?;
                match method {
                    "refresh-gpu" => monitor.refresh_gpu().await,
                    "refresh-slurm" => monitor.refresh_slurm().await,
                    "refresh-storage" => monitor.refresh_storage().await,
                    "set-slurm-scope" => {
                        monitor
                            .set_slurm_scope(string_argument(&args, 1, "作业范围")?)
                            .await?;
                    }
                    _ => return monitor.action(method, &args[1..]).await,
                }
                return Ok(Value::Null);
            }
            _ => {}
        }
        let lock = self
            .operations
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
        let _operation = lock.lock().await;
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        // A queued save may have changed the endpoint while this operation
        // awaited its turn. Connect only the latest persisted profile.
        let profile = self.profile(&id).await?;
        match method {
            "connect" => {
                self.start_connection(&id, args.get(1)).await?;
            }
            "disconnect" => {
                let remembered = self.forget_connection(&id).await;
                // A disk error must not leave a live SSH connection open when
                // the user explicitly asks to disconnect it.
                self.disconnect(&id).await?;
                remembered?;
            }
            "delete-profile" => {
                self.forget_connection(&id).await?;
                self.disconnect(&id).await?;
                self.terminals.remove_profile(&id).await;
                self.store.lock().await.as_mut().unwrap().remove(&id)?;
                self.secrets.lock().unwrap().remove(&id);
                self.states.lock().unwrap().remove(&id);
            }
            "update-gpu" | "set-gpu-scope" | "set-tunnel" => {
                let mut updated = self.profile(&id).await?;
                let mut requested_scope: Option<String> = None;
                if method != "set-tunnel" {
                    if method == "set-gpu-scope" {
                        let scope = string_argument(&args, 1, "显卡范围")?;
                        if !matches!(scope, "mine" | "all") {
                            return Err("显卡范围应为个人或全部".into());
                        }
                        requested_scope = Some(scope.to_owned());
                        let live_monitor = self
                            .devices
                            .lock()
                            .unwrap()
                            .get(&id)
                            .and_then(|d| d.monitor.lock().unwrap().clone());
                        let slurm_no_node_gpu = match live_monitor {
                            Some(monitor) => monitor.slurm_without_node_gpu().await,
                            None => false,
                        };
                        updated["gpu"]["scope"] = if scope == "all" && slurm_no_node_gpu {
                            json!("auto")
                        } else {
                            json!(scope)
                        };
                    } else {
                        updated["gpu"] = model::gpu_settings(argument(&args, 1, "显卡设置")?)?;
                    }
                } else {
                    let tunnel_id = string_argument(&args, 1, "隧道标识")?;
                    let enabled = argument(&args, 2, "启用状态")?
                        .as_bool()
                        .ok_or("启用状态格式不正确")?;
                    let tunnel = updated["tunnels"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|t| t["id"] == tunnel_id)
                        .ok_or("隧道不存在")?;
                    tunnel["enabled"] = json!(enabled);
                }
                let result = self
                    .store
                    .lock()
                    .await
                    .as_mut()
                    .unwrap()
                    .save(&updated, None)?;
                let device = self.devices.lock().unwrap().get(&id).cloned();
                if let Some(device) = device {
                    *device.profile.lock().unwrap() = updated.clone();
                    if method != "set-tunnel" {
                        let monitor = device.monitor.lock().unwrap().clone();
                        if let Some(monitor) = monitor {
                            if let Some(scope) = requested_scope.as_deref() {
                                monitor
                                    .set_gpu_scope(scope, updated["gpu"].clone())
                                    .await?;
                            } else {
                                monitor.update_gpu(updated["gpu"].clone()).await?;
                            }
                        }
                    } else {
                        let connection = device.connection.lock().unwrap().clone();
                        if let Some(connection) = connection {
                            connection
                                .set_tunnel(
                                    string_argument(&args, 1, "隧道标识")?,
                                    argument(&args, 2, "启用状态")?.as_bool().unwrap(),
                                )
                                .await?;
                        }
                    }
                } else {
                    self.update_disconnected_profile(&updated, false);
                }
                return Ok(if method != "set-tunnel" {
                    result
                } else {
                    Value::Null
                });
            }
            "restart-tunnel" => {
                let tunnel_id = string_argument(&args, 1, "隧道标识")?;
                let rule = profile["tunnels"]
                    .as_array()
                    .and_then(|rules| rules.iter().find(|rule| rule["id"] == tunnel_id))
                    .ok_or("隧道不存在")?;
                if rule["enabled"] == false {
                    return Err("请先启用隧道".into());
                }
                let device = self.connected(&id)?;
                let connection = device
                    .connection
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("请先连接设备")?;
                connection.restart_tunnel(tunnel_id).await?;
            }
            _ => return Err("不支持的应用操作".into()),
        }
        Ok(Value::Null)
    }
    fn update_disconnected_profile(&self, profile: &Value, reset: bool) {
        let id = profile["id"].as_str().unwrap();
        let mut events = self.state_events.lock().unwrap();
        let mut states = self.states.lock().unwrap();
        let mut state = model::blank_state(profile);
        if !reset {
            if let Some(previous) = states.get_mut(id) {
                for key in ["events", "gpu", "slurm", "storage"] {
                    state[key] = previous[key].take();
                }
                if state["gpu"]["scope"] != crate::monitor::normalize_gpu(&profile["gpu"])["scope"]
                {
                    state["gpu"] = crate::monitor::blank_gpu(&profile["gpu"]);
                }
                state["gpu"]["intervalSec"] = profile["gpu"]["intervalSec"].clone();
            }
        }
        let payload = events.encode(&mut state, Change::Full);
        states.insert(id.into(), state);
        drop(states);
        (self.sink)("lion:state", payload);
    }
    pub async fn shutdown(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        for test in self.connection_tests.lock().unwrap().values() {
            test.cancel.cancel();
        }
        self.files.shutdown().await;
        self.terminals.shutdown().await;
        (self.sink)(
            "lion:shutdown",
            json!({"phase":"closing","message":locale::text(self.resolved_language(), "正在关闭隧道和服务器连接…", "Closing tunnels and SSH connections…")}),
        );
        let ids: Vec<_> = self.devices.lock().unwrap().keys().cloned().collect();
        for id in ids {
            let _ = self.disconnect(&id).await;
        }
        self.secrets.lock().unwrap().clear();
    }
    pub fn kill(&self) {
        for test in self.connection_tests.lock().unwrap().values() {
            test.cancel.cancel();
        }
        self.terminals.kill();
        for (_, device) in self.devices.lock().unwrap().drain() {
            device.desired.store(false, Ordering::SeqCst);
            device.cancel.cancel();
            if let Some(tm) = device.task_manager.lock().unwrap().take() {
                tm.stop();
            }
            if let Some(task) = device.task.lock().unwrap().take() {
                task.abort();
            }
        }
        self.secrets.lock().unwrap().clear();
    }
    pub fn resume_after_failed_update(&self) {
        self.files.resume_after_failed_update();
        self.terminals.resume();
        self.finished.store(false, Ordering::SeqCst);
        self.quitting.store(false, Ordering::SeqCst);
        (self.sink)("lion:shutdown", Value::Null);
    }
    pub fn quit(self: &Arc<Self>, app: &AppHandle) {
        self.quit_with_code(app, 0);
    }
    pub fn quit_with_code(self: &Arc<Self>, app: &AppHandle, code: i32) {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return;
        }
        let service = self.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(detached) = app.try_state::<Arc<crate::detached::DetachedManager>>() {
                detached.close_all(&app).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(25), service.shutdown()).await;
            service.kill();
            service.finished.store(true, Ordering::SeqCst);
            app.exit(code);
        });
    }
}

pub fn apply_theme(app: &AppHandle, theme: &Value) {
    let preference = theme["preference"].as_str().unwrap_or("system");
    if let Some(service) = app.try_state::<Arc<Service>>() {
        let mut previous = service.theme_preference.lock().unwrap();
        if previous.as_deref() == Some(preference) {
            return;
        }
        *previous = Some(preference.into());
    }
    let native = match preference {
        "dark" => Some(tauri::Theme::Dark),
        "light" => Some(tauri::Theme::Light),
        _ => None,
    };
    for window in app.webview_windows().values() {
        let _ = window.set_theme(native);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn appearance_events_and_initial_snapshot_follow_committed_background_and_skin() {
        let dir = tempfile::tempdir().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let service = Service::open(
            dir.path().to_path_buf(),
            "light",
            Arc::new(move |event, value| {
                if event == "lion:appearance" {
                    recorded.lock().unwrap().push(value);
                }
            }),
        );
        let initial = service.request("initial", vec![]).await.unwrap();
        assert_eq!(initial["appearance"]["skin"], "classic");
        assert_eq!(initial["theme"]["preference"], "system");
        assert_eq!(initial["appearance"]["background"]["opacity"], 30);
        assert_eq!(initial["appearance"]["background"]["blur"], 45);
        let first = service
            .request("set-skin", vec![json!("slate")])
            .await
            .unwrap();
        assert_eq!(first["skin"], "slate");
        for args in [
            vec![],
            vec![json!("42")],
            vec![json!(4.5)],
            vec![json!(42), json!(43)],
        ] {
            assert!(service
                .request("set-background-opacity", args.clone())
                .await
                .is_err());
            assert!(service
                .request("set-background-blur", args)
                .await
                .is_err());
        }
        assert!(service
            .request("set-skin", vec![json!("dark")])
            .await
            .is_err());
        assert!(service
            .request("pick-background-image", vec![json!("caller.png")])
            .await
            .is_err());
        let image = dir.path().join("source.png");
        let bytes = crate::background::tests::png_fixture();
        std::fs::write(&image, &bytes).unwrap();
        let candidate = service.stage_background(image).await.unwrap();
        let token = candidate["token"].clone();
        assert_eq!(
            service.staged_background_image(uuid::Uuid::parse_str(token.as_str().unwrap()).unwrap()).await.unwrap(),
            bytes
        );
        assert_eq!(*events.lock().unwrap(), vec![first.clone()]);
        assert_eq!(service.request("initial", vec![]).await.unwrap()["appearance"], first);
        let imported = service.request("commit-background-image", vec![token]).await.unwrap();
        assert_eq!(imported["background"]["file"], candidate["file"]);
        let revision = imported["background"]["revision"].as_u64().unwrap();
        assert_eq!(service.background_image(revision).await.unwrap(), bytes);
        let opacity = service
            .request("set-background-opacity", vec![json!(43)])
            .await
            .unwrap();
        assert_eq!(opacity["background"]["revision"], revision);
        let blur = service
            .request("set-background-blur", vec![json!(72)])
            .await
            .unwrap();
        assert_eq!(blur["background"]["blur"], 72);
        assert_eq!(blur["background"]["revision"], revision);
        let reread = service.request("initial", vec![]).await.unwrap();
        assert_eq!(reread["appearance"], blur);
        assert_eq!(reread["theme"], initial["theme"]);
        let cleared = service
            .request("clear-background-image", vec![])
            .await
            .unwrap();
        assert!(service.background_image(revision).await.is_err());
        assert_eq!(cleared["background"]["file"], Value::Null);
        assert_eq!(cleared["background"]["opacity"], 43);
        assert_eq!(cleared["background"]["blur"], 72);
        assert_eq!(
            *events.lock().unwrap(),
            vec![first, imported, opacity, blur, cleared]
        );
    }

    #[tokio::test]
    async fn language_changes_are_validated_persisted_and_emitted_after_commit() {
        let temporary = tempfile::tempdir().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let service = Service::open(
            temporary.path().to_path_buf(),
            "light",
            Arc::new(move |event, value| {
                recorded.lock().unwrap().push((event.to_owned(), value));
            }),
        );
        let initial = service.request("initial", vec![]).await.unwrap();
        assert_eq!(initial["language"]["preference"], "system");
        for preference in ["en", "zh", "system"] {
            let language = service
                .request("set-language", vec![json!(preference)])
                .await
                .unwrap();
            assert_eq!(language["preference"], preference);
            assert_eq!(
                language["resolved"],
                locale::resolve(preference, service.system_language)
            );
            assert_eq!(
                Store::open(temporary.path().to_path_buf())
                    .unwrap()
                    .settings["language"],
                preference
            );
            assert_eq!(
                events.lock().unwrap().last().unwrap(),
                &("lion:language".into(), language)
            );
        }
        let count = events.lock().unwrap().len();
        for invalid in [
            vec![],
            vec![json!("fr")],
            vec![json!(false)],
            vec![json!("en"), json!("zh")],
        ] {
            assert!(service.request("set-language", invalid).await.is_err());
        }
        assert_eq!(service.language_state()["preference"], "system");
        assert_eq!(events.lock().unwrap().len(), count);
        service
            .request("set-language", vec![json!("en")])
            .await
            .unwrap();
        let reopened = Service::open(temporary.path().to_path_buf(), "light", Arc::new(|_, _| {}));
        assert_eq!(
            reopened.language_state(),
            json!({"preference":"en", "resolved":"en"})
        );
    }

    #[test]
    fn windows_data_defaults_keep_existing_development_and_portable_layouts() {
        let manifest = Path::new("workspace/src-tauri");
        let executable = Path::new("installed/Lion SSH.exe");
        assert_eq!(
            select_data_directory(None, true, true, manifest, Some(executable), None).unwrap(),
            PathBuf::from("workspace/data")
        );
        assert_eq!(
            select_data_directory(None, true, false, manifest, Some(executable), None).unwrap(),
            PathBuf::from("installed/data")
        );
        assert!(
            select_data_directory(None, true, false, manifest, None, None)
                .unwrap_err()
                .contains("无法确定应用程序目录")
        );
    }

    #[test]
    fn macos_and_linux_data_use_writable_platform_directories_in_all_builds() {
        let manifest = Path::new("workspace/src-tauri");
        for base in [
            "/Users/fixture/Library/Application Support",
            "/home/fixture/.local/share",
            "/custom-xdg-data",
        ] {
            for development in [true, false] {
                assert_eq!(
                    select_data_directory(
                        None,
                        false,
                        development,
                        manifest,
                        Some(Path::new("readonly/app")),
                        Some(Path::new(base))
                    )
                    .unwrap(),
                    Path::new(base).join("tools.lion.ssh")
                );
            }
        }
        assert!(
            select_data_directory(None, false, false, manifest, None, None)
                .unwrap_err()
                .contains("LION_DATA_DIR")
        );
    }

    #[test]
    fn explicit_data_directory_takes_priority_without_changing_relative_overrides() {
        for windows in [false, true] {
            for directory in [
                PathBuf::from("custom-relative-data"),
                std::env::temp_dir().join("lion-explicit-data"),
            ] {
                assert_eq!(
                    select_data_directory(
                        Some(directory.clone()),
                        windows,
                        false,
                        Path::new(""),
                        None,
                        None
                    )
                    .unwrap(),
                    directory
                );
            }
        }
    }
    #[test]
    fn native_control_methods_are_not_exposed_to_webview() {
        for method in [
            "shutdown",
            "native-theme",
            "encrypt",
            "decrypt",
            "pick-key",
            "exec",
            "read-file",
        ] {
            assert!(!PUBLIC_METHODS.contains(&method));
        }
    }
    #[test]
    fn secrets_only_accept_bounded_strings() {
        assert!(clean_secrets(Some(&json!({"password":42}))).is_err());
        assert_eq!(
            clean_secrets(Some(
                &json!({"password":"abc","remember":true,"command":"rm"})
            ))
            .unwrap(),
            json!({"password":"abc"})
        );
    }

    fn fixture() -> (PathBuf, Arc<Service>, Value) {
        let directory = std::env::temp_dir().join(format!("lion-service-{}", uuid::Uuid::new_v4()));
        let service = Service::open(directory.clone(), "light", Arc::new(|_, _| {}));
        let profile = json!({"id":"queued-device","name":"existing","host":"127.0.0.1","port":1,"username":"fixture","authType":"password","autoReconnect":false,"tunnels":[]});
        (directory, service, profile)
    }

    #[tokio::test]
    async fn sync_retires_active_route_and_stale_save_detaches() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Service::open(temporary.path().into(), "light", Arc::new(|_, _| {}));
        let file = temporary.path().join("config");
        std::fs::write(&file, "Host x\n HostName first\n User test").unwrap();
        service
            .request("set-ssh-config-path", vec![json!(file)])
            .await
            .unwrap();
        let mut draft = service
            .request("list-ssh-config-hosts", vec![])
            .await
            .unwrap()[0]["draft"]
            .clone();
        draft["id"] = json!("sync-fixture");
        service
            .request("save-profile", vec![draft.clone()])
            .await
            .unwrap();
        let profile = service.profile("sync-fixture").await.unwrap();
        service.request("initial", vec![]).await.unwrap();
        let unrelated = json!({"id":"other","name":"other","host":"localhost","username":"test","authType":"password"});
        service.request("save-profile", vec![unrelated]).await.unwrap();
        // A connection may come online after an apparently harmless preview.
        std::fs::write(&file, "Host x\n HostName second\n User test").unwrap();
        let offline = service.request("preview-ssh-config-path", vec![json!(file)]).await.unwrap();
        assert_eq!(offline["devices"], json!([]));
        let connecting = service.operation_lock("sync-fixture").lock_owned().await;
        let apply = service.request("set-ssh-config-path", vec![json!(file), offline["token"].clone()]);
        tokio::pin!(apply);
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut apply).await.is_err());
        let device = Arc::new(Device {
            session_id: uuid::Uuid::new_v4(),
            id: "sync-fixture".into(),
            profile: Mutex::new(profile),
            secrets: Mutex::new(json!({})),
            desired: AtomicBool::new(true),
            cancel: CancellationToken::new(),
            trust: Mutex::new(None),
            connection: Mutex::new(None),
            monitor: Mutex::new(None),
            task_manager: Mutex::new(None),
            task: Mutex::new(None),
        });
        service
            .devices
            .lock()
            .unwrap()
            .insert(device.id.clone(), device.clone());

        service.status(&device.id, "connected", None);
        drop(connecting);
        assert!(apply.await.unwrap_err().contains("重新应用"));
        let tool = service.detached_initial("other").await.unwrap();
        assert_eq!(tool["states"].as_array().unwrap().len(), 1);
        assert_eq!(tool["profiles"].as_array().unwrap().len(), 1);
        assert_eq!(tool["states"][0]["profileId"], "other");
        assert!(tool["sshConfig"].is_null());
        let view = service.request("initial", vec![]).await.unwrap();
        assert_eq!(view["profiles"][0]["host"], "first");
        let affected = service.request("preview-ssh-config-path", vec![json!(file)]).await.unwrap();
        assert_eq!(affected["devices"], json!(["x"]));
        assert!(service.request("set-ssh-config-path", vec![json!(file)]).await.is_err());
        service.secrets.lock().unwrap().insert(device.id.clone(), json!({"password":"old"}));
        {
            let mut guard = service.store.lock().await;
            let store = guard.as_mut().unwrap();
            store.set_connection_state(&device.id, true).unwrap();
            store.dir = temporary.path().join("missing-data-directory");
        }
        let approved = vec![json!(file), affected["token"].clone()];
        assert!(service.request("set-ssh-config-path", approved.clone()).await.is_err());
        {
            let mut guard = service.store.lock().await;
            let store = guard.as_mut().unwrap();
            store.dir = temporary.path().into();
            assert_eq!(store.connected_profile_ids(), vec![device.id.clone()]);
        }
        assert_eq!(service.secrets.lock().unwrap()[&device.id]["password"], "old");
        assert_eq!(service.profile(&device.id).await.unwrap()["host"], "first");
        assert!(!device.cancel.is_cancelled());
        assert!(device.desired.load(Ordering::SeqCst));
        tokio::time::timeout(Duration::from_secs(2), service.request("set-ssh-config-path", approved))
            .await.unwrap().unwrap();
        assert!(service.secrets.lock().unwrap()[&device.id]["password"].is_null());
        assert!(Store::open(temporary.path().into()).unwrap().connected_profile_ids().is_empty());
        assert!(device.cancel.is_cancelled());
        assert!(service.devices.lock().unwrap().is_empty());
        assert_eq!(
            service.states.lock().unwrap()[&device.id]["status"],
            "disconnected"
        );
        assert_eq!(service.profile(&device.id).await.unwrap()["host"], "second");
        std::fs::remove_file(&file).unwrap();
        let saved = service.request("save-profile", vec![draft]).await.unwrap();
        assert_eq!(saved["host"], "second");
        assert_eq!(saved["syncWithSshConfig"], false);
        assert!(saved["sshConfigAlias"].is_null());
        let mut broken = saved;
        broken["strictHostKeyChecking"] = json!("accept-new");
        broken["userKnownHostsFile"] = json!(temporary.path());
        assert!(service.route_fingerprints(&broken).await.is_err());
    }
    #[tokio::test]
    async fn config_ipc_syncs_before_restore_and_rejects_custom_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let service = Service::open(dir.path().into(), "light", Arc::new(|_, _| {}));
        let file = dir.path().join("config");
        std::fs::write(&file, "Host leonardo\nHostName one\nUser user").unwrap();
        let status = service
            .request("set-ssh-config-path", vec![json!(file)])
            .await
            .unwrap();
        assert_eq!(status["hostCount"], 1);
        let listed = service
            .request("list-ssh-config-hosts", vec![])
            .await
            .unwrap();
        let draft = listed[0]["draft"].clone();
        let id = draft["id"].clone();
        service
            .request("save-profile", vec![draft.clone()])
            .await
            .unwrap();
        service
            .request("set-gpu-scope", vec![id.clone(), json!("mine")])
            .await
            .unwrap();
        std::fs::write(&file, "Host leonardo\nHostName two\nUser user").unwrap();
        let snapshot = service.request("initial", vec![]).await.unwrap();
        assert_eq!(snapshot["profiles"][0]["host"], "two");
        assert_eq!(snapshot["profiles"][0]["gpu"]["scope"], "mine");
        std::fs::write(&file, "Host leonardo\nProxyCommand nc %h %p").unwrap();
        assert!(service
            .request("connect", vec![id])
            .await
            .unwrap_err()
            .contains("ProxyCommand"));
        assert!(service
            .request(
                "test-connection",
                vec![json!(format!("probe:{}", uuid::Uuid::new_v4())), draft]
            )
            .await
            .unwrap_err()
            .contains("ProxyCommand"));
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "Host leonardo\nProxyCommand nc %h %p"
        );
    }
    #[tokio::test]
    async fn queued_connect_uses_the_profile_committed_before_its_turn() {
        let (directory, service, mut profile) = fixture();
        service
            .request("save-profile", vec![profile.clone()])
            .await
            .unwrap();
        let lock = service.operations.lock().unwrap()["queued-device"].clone();
        let guard = lock.lock().await;
        let requester = service.clone();
        let mut pending = tokio::spawn(async move {
            requester
                .request(
                    "connect",
                    vec![json!("queued-device"), json!({"password":"fixture"})],
                )
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        // Simulate the preceding queued save committing while connect awaits.
        profile["port"] = json!(2);
        service
            .store
            .lock()
            .await
            .as_mut()
            .unwrap()
            .save(&profile, None)
            .unwrap();
        drop(guard);
        pending.await.unwrap().unwrap();
        let actual = service.devices.lock().unwrap()["queued-device"]
            .profile
            .lock()
            .unwrap()
            .clone();
        assert_eq!(actual["port"], 2);
        service.shutdown().await;
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn queued_save_is_rejected_after_shutdown() {
        let (directory, service, mut profile) = fixture();
        service
            .request("save-profile", vec![profile.clone()])
            .await
            .unwrap();
        let lock = service.operations.lock().unwrap()["queued-device"].clone();
        let guard = lock.lock().await;
        profile["name"] = json!("should not be saved");
        let requester = service.clone();
        let mut pending =
            tokio::spawn(async move { requester.request("save-profile", vec![profile]).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        service.shutdown().await;
        drop(guard);
        assert!(pending.await.unwrap().unwrap_err().contains("关闭"));
        let stored: Value =
            serde_json::from_slice(&std::fs::read(directory.join("profiles.json")).unwrap())
                .unwrap();
        assert_eq!(stored[0]["name"], "existing");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn invalid_credentials_cannot_remove_a_saved_secret() {
        let (directory, service, profile) = fixture();
        service
            .request("save-profile", vec![profile.clone()])
            .await
            .unwrap();
        // This validation regression test needs opaque saved data, not access
        // to an interactive macOS Keychain or Linux Secret Service in CI.
        std::fs::write(
            directory.join("credentials.json"),
            r#"{"queued-device":"native:v1:opaque-fixture"}"#,
        )
        .unwrap();
        let service = Service::open(directory.clone(), "light", Arc::new(|_, _| {}));
        let before = std::fs::read(directory.join("credentials.json")).unwrap();
        assert!(service
            .request(
                "save-profile",
                vec![profile, json!({"password":42,"remember":false})]
            )
            .await
            .is_err());
        assert_eq!(
            std::fs::read(directory.join("credentials.json")).unwrap(),
            before
        );
        service.shutdown().await;
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn reorder_profiles_persists_new_order_and_validates_input() {
        let (directory, service, mut first) = fixture();
        first["id"] = json!("a");
        first["name"] = json!("Alpha");
        let mut second = first.clone();
        second["id"] = json!("b");
        second["name"] = json!("Beta");
        service.request("save-profile", vec![first]).await.unwrap();
        service.request("save-profile", vec![second]).await.unwrap();

        let reordered = service
            .request("reorder-profiles", vec![json!(["b", "a"])])
            .await
            .unwrap();
        let ids: Vec<&str> = reordered
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["b", "a"]);

        assert!(service
            .request("reorder-profiles", vec![json!("not-an-array")])
            .await
            .is_err());

        let stored: Value =
            serde_json::from_slice(&std::fs::read(directory.join("profiles.json")).unwrap())
                .unwrap();
        assert_eq!(stored[0]["id"], "b");
        assert_eq!(stored[1]["id"], "a");
        service.shutdown().await;
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn connect_rejects_stale_supplied_secrets_when_ssh_config_sync_changes_login() {
        let dir = tempfile::tempdir().unwrap();
        let updated_events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&updated_events);
        let service = Service::open(
            dir.path().into(),
            "light",
            Arc::new(move |event, payload| {
                if event == "lion:profile-updated" {
                    recorded.lock().unwrap().push(payload);
                }
            }),
        );
        let config = dir.path().join("config");
        std::fs::write(
            &config,
            "Host target\n HostName server-a.example\n User alice\n ProxyJump gate\nHost gate\n HostName jump-a.example\n User jumpuser\n",
        )
        .unwrap();
        service
            .request("set-ssh-config-path", vec![json!(config)])
            .await
            .unwrap();
        let mut draft = service
            .request("list-ssh-config-hosts", vec![])
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["alias"] == "target")
            .unwrap()["draft"]
            .clone();
        draft["id"] = json!("synced-device");
        let saved = service
            .request("save-profile", vec![draft])
            .await
            .unwrap();
        assert_eq!(saved["host"], "server-a.example");
        let hop_id = saved["jumpHosts"][0]["id"].as_str().unwrap().to_owned();

        // Target host changes in SSH config right before connecting with remember=false password.
        std::fs::write(
            &config,
            "Host target\n HostName server-b.example\n User alice\n ProxyJump gate\nHost gate\n HostName jump-a.example\n User jumpuser\n",
        )
        .unwrap();
        let err = service
            .request(
                "connect",
                vec![json!("synced-device"), json!({"password": "secret-for-server-a"})],
            )
            .await
            .unwrap_err();
        assert!(err.contains("SSH 配置已更新"));
        assert!(service.devices.lock().unwrap().is_empty());
        assert!(service
            .secrets
            .lock()
            .unwrap()
            .get("synced-device")
            .is_none_or(|v| v["password"].is_null()));
        assert_eq!(
            service.profile("synced-device").await.unwrap()["host"],
            "server-b.example"
        );
        assert_eq!(updated_events.lock().unwrap().len(), 1);

        // Jump host login changes right before connecting with a supplied jump-host passphrase.
        std::fs::write(
            &config,
            "Host target\n HostName server-b.example\n User alice\n ProxyJump gate\nHost gate\n HostName jump-b.example\n User jumpuser\n",
        )
        .unwrap();
        let err = service
            .request(
                "connect",
                vec![
                    json!("synced-device"),
                    json!({"jumpHosts": { hop_id: {"passphrase": "secret-for-jump-a"} }}),
                ],
            )
            .await
            .unwrap_err();
        assert!(err.contains("SSH 配置已更新"));
        assert!(service.devices.lock().unwrap().is_empty());
        assert_eq!(
            service.profile("synced-device").await.unwrap()["jumpHosts"][0]["host"],
            "jump-b.example"
        );
        service.shutdown().await;
    }

    #[tokio::test]
    async fn set_gpu_scope_all_on_slurm_without_node_gpu_persists_auto_with_session_override() {
        struct SlurmNoGpuExec;
        #[async_trait::async_trait]
        impl ssh::Executor for SlurmNoGpuExec {
            async fn exec(
                &self,
                command: &str,
                _timeout: Duration,
                _max_output: usize,
            ) -> Result<ssh::CommandOutput, String> {
                if command.starts_with("squeue") {
                    return Ok(ssh::CommandOutput {
                        stdout: "PRIORITY|JOBID|PARTITION|USER|ST|TIME|NODES|NODELIST(REASON)|NAME\n".into(),
                        stderr: String::new(),
                        exit_code: Some(0),
                    });
                }
                if command.starts_with("nvidia-smi") {
                    return Ok(ssh::CommandOutput {
                        stdout: String::new(),
                        stderr: "bash: nvidia-smi: command not found\n".into(),
                        exit_code: Some(127),
                    });
                }
                Err(format!("Unexpected command: {command}"))
            }
        }

        let (directory, service, mut profile) = fixture();
        profile["gpu"] = json!({"scope": "all", "enabled": true, "intervalSec": 5});
        service
            .request("save-profile", vec![profile.clone()])
            .await
            .unwrap();
        let saved = service.profile("queued-device").await.unwrap();
        let monitor = Monitor::new(saved.clone(), Arc::new(SlurmNoGpuExec), Arc::new(|_, _| {}));
        monitor.refresh_slurm().await;
        monitor.refresh_gpu().await;
        assert!(monitor.slurm_without_node_gpu().await);

        let device = Arc::new(Device {
            session_id: uuid::Uuid::new_v4(),
            id: "queued-device".into(),
            profile: Mutex::new(saved),
            secrets: Mutex::new(json!({})),
            desired: AtomicBool::new(true),
            cancel: CancellationToken::new(),
            trust: Mutex::new(None),
            connection: Mutex::new(None),
            monitor: Mutex::new(Some(monitor)),
            task_manager: Mutex::new(None),
            task: Mutex::new(None),
        });
        service
            .devices
            .lock()
            .unwrap()
            .insert("queued-device".into(), device);

        let updated = service
            .request("set-gpu-scope", vec![json!("queued-device"), json!("all")])
            .await
            .unwrap();
        assert_eq!(updated["gpu"]["scope"], "auto");
        let stored: Value =
            serde_json::from_slice(&std::fs::read(directory.join("profiles.json")).unwrap())
                .unwrap();
        assert_eq!(stored[0]["gpu"]["scope"], "auto");
        service.shutdown().await;
        std::fs::remove_dir_all(directory).unwrap();
    }
}
