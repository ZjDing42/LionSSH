//! SFTP operations reuse authenticated SSH transports. File bytes never enter the store.
use crate::{
    service::Service,
    ssh::{Connection, Executor, TransferSftp},
    transfers::Transfers,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use russh_sftp::{client::SftpSession, protocol::OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex as AsyncMutex,
    task::JoinSet,
};

pub const TEXT_LIMIT: usize = 5 * 1024 * 1024;
const PREVIEW_LIMIT: u64 = 20 * 1024 * 1024;
const DELETE_CONCURRENCY: usize = 24;
const DELETE_SCAN_LIMIT: usize = 200_000;
const DELETE_EXEC_TIMEOUT: Duration = Duration::from_secs(300);
type CachedSession = Arc<AsyncMutex<Option<(Arc<Connection>, Arc<SftpSession>)>>>;
type CachedTransferSession = Arc<AsyncMutex<Option<(Arc<Connection>, Arc<TransferSftp>)>>>;

pub struct FileManager {
    sessions: Mutex<HashMap<String, CachedSession>>,
    transfer_sessions: Mutex<HashMap<String, CachedTransferSession>>,
    open_gates: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    pub download_directory: Mutex<Option<std::path::PathBuf>>,
    #[cfg(target_os = "linux")]
    pub drag_caches: Mutex<Vec<Arc<tempfile::TempDir>>>,
    pub transfers: Arc<Transfers>,
}

pub fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("缺少文件参数：{key}"))
}
pub fn valid_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.len() > 32768 || path.contains('\0') {
        return Err("文件路径无效".into());
    }
    Ok(())
}
pub fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.len() > 255
        || name.contains(['/', '\0'])
    {
        return Err("文件名无效".into());
    }
    Ok(())
}
pub fn join(parent: &str, name: &str) -> String {
    format!("{}/{}", parent.trim_end_matches('/'), name)
}
pub fn parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(p, _)| if p.is_empty() { "/" } else { p })
        .unwrap_or(".")
}
pub fn name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// Capture the actual login route once at authentication. A profile ID can be
// reused for another server while a detached or offline draft is still open.
pub(crate) fn editor_target(profile: &Value) -> String {
    let route: Vec<_> = crate::model::connection_endpoints(profile)
        .into_iter()
        .map(|hop| {
            json!([
                hop["host"],
                hop["port"].as_u64().unwrap_or(22),
                hop["username"]
            ])
        })
        .collect();
    digest(json!([profile["id"], route]).to_string().as_bytes())
}

fn editor_revision(target: &str, data: &[u8]) -> String {
    format!("{target}:{}", digest(data))
}

impl FileManager {
    pub fn new(transfers_path: Option<std::path::PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            transfer_sessions: Mutex::new(HashMap::new()),
            open_gates: Mutex::new(HashMap::new()),
            download_directory: Mutex::new(None),
            #[cfg(target_os = "linux")]
            drag_caches: Mutex::new(Vec::new()),
            transfers: Transfers::new(transfers_path),
        })
    }
    pub async fn shutdown(&self) {
        self.transfers.shutdown().await;
        self.sessions.lock().unwrap().clear();
        self.transfer_sessions.lock().unwrap().clear();
    }
    pub fn resume_after_failed_update(&self) {
        self.transfers.resume_after_failed_update();
    }
    pub fn invalidate(&self, profile: &str) {
        self.sessions.lock().unwrap().remove(profile);
        self.transfer_sessions.lock().unwrap().remove(profile);
    }

    pub async fn session(
        &self,
        service: &Service,
        profile: &str,
    ) -> Result<Arc<SftpSession>, String> {
        let connection = service.file_connection(profile)?;
        self.session_for(profile, connection).await
    }

    async fn session_for(
        &self,
        profile: &str,
        connection: Arc<Connection>,
    ) -> Result<Arc<SftpSession>, String> {
        let cache = self
            .sessions
            .lock()
            .unwrap()
            .entry(profile.into())
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone();
        {
            let cached = cache.lock().await;
            if let Some((owner, session)) = cached.as_ref() {
                if Arc::ptr_eq(owner, &connection) {
                    return Ok(session.clone());
                }
            }
        }
        let gate = self
            .open_gates
            .lock()
            .unwrap()
            .entry(profile.into())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
        let _gate_guard = gate.lock().await;
        {
            let cached = cache.lock().await;
            if let Some((owner, session)) = cached.as_ref() {
                if Arc::ptr_eq(owner, &connection) {
                    return Ok(session.clone());
                }
            }
        }
        let session = match connection.open_sftp().await {
            Ok(session) => session,
            Err(error) => {
                let trans_cache = self.transfer_sessions.lock().unwrap().get(profile).cloned();
                let mut evicted = false;
                if let Some(trans_cache) = trans_cache {
                    let mut trans = trans_cache.lock().await;
                    if let Some((_, old)) = trans.as_ref() {
                        if Arc::strong_count(old) == 1 {
                            let (_, old) = trans.take().unwrap();
                            let _ = old.raw.close_session();
                            evicted = true;
                        }
                    }
                }
                if evicted {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    connection.open_sftp().await?
                } else {
                    return Err(error);
                }
            }
        };
        let session = Arc::new(session);
        *cache.lock().await = Some((connection, session.clone()));
        Ok(session)
    }

    pub async fn transfer_session(
        &self,
        service: &Arc<Service>,
        profile: &str,
    ) -> Result<Arc<TransferSftp>, String> {
        self.transfers.cleanup_profile(service, profile);
        let connection = service.file_connection(profile)?;
        let cache = self
            .transfer_sessions
            .lock()
            .unwrap()
            .entry(profile.into())
            .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
            .clone();
        {
            let cached = cache.lock().await;
            if let Some((owner, session)) = cached.as_ref() {
                if Arc::ptr_eq(owner, &connection) {
                    return Ok(session.clone());
                }
            }
        }
        let gate = self
            .open_gates
            .lock()
            .unwrap()
            .entry(profile.into())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
        let _gate_guard = gate.lock().await;
        {
            let cached = cache.lock().await;
            if let Some((owner, session)) = cached.as_ref() {
                if Arc::ptr_eq(owner, &connection) {
                    return Ok(session.clone());
                }
            }
        }
        let session = match connection.open_transfer_sftp().await {
            Ok(session) => session,
            Err(error) => {
                let browse_cache = self.sessions.lock().unwrap().get(profile).cloned();
                let mut evicted = false;
                if let Some(browse_cache) = browse_cache {
                    let mut browse = browse_cache.lock().await;
                    if let Some((_, old)) = browse.as_ref() {
                        if Arc::strong_count(old) == 1 {
                            let (_, old) = browse.take().unwrap();
                            let _ = old.close().await;
                            evicted = true;
                        }
                    }
                }
                if evicted {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    connection.open_transfer_sftp().await?
                } else {
                    return Err(error);
                }
            }
        };
        let session = Arc::new(session);
        *cache.lock().await = Some((connection, session.clone()));
        Ok(session)
    }

    pub async fn request(
        self: &Arc<Self>,
        service: &Arc<Service>,
        action: &str,
        args: &Value,
    ) -> Result<Value, String> {
        match action {
            "transfers" => return Ok(self.transfers.list()),
            "transfer" => return self.transfers.enqueue(service, args).await,
            "control" => return self.transfers.control(service, args),
            _ => {}
        }
        let profile = field(args, "profileId")?;
        // Keep the file revision, SFTP session and atomic rename on the
        // very same transport, even if a reconnect races this operation.
        let connection = service.file_connection(profile)?;
        let session = self.session_for(profile, connection.clone()).await?;
        let path = args["path"].as_str().unwrap_or(".");
        valid_path(path)?;
        let path = if path == "~" {
            ".".into()
        } else if let Some(tail) = path.strip_prefix("~/") {
            join(
                &session.canonicalize(".").await.map_err(|e| e.to_string())?,
                tail,
            )
        } else {
            path.to_owned()
        };
        let result = match action {
            "list" => list(&session, &path).await,
            "complete" => {
                let (directory, prefix) = path
                    .rsplit_once('/')
                    .map(|(p, n)| (if p.is_empty() { "/" } else { p }, n))
                    .unwrap_or((".", path.as_str()));
                let directory = session
                    .canonicalize(directory)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut choices = Vec::new();
                for entry in session
                    .read_dir(directory.clone())
                    .await
                    .map_err(|e| e.to_string())?
                {
                    let label = entry.file_name();
                    if !label.starts_with(prefix) || valid_name(&label).is_err() {
                        continue;
                    }
                    let candidate = join(&directory, &label);
                    let directory = entry.file_type().is_dir()
                        || entry.file_type().is_symlink()
                            && session
                                .metadata(candidate.clone())
                                .await
                                .is_ok_and(|m| m.is_dir());
                    if directory {
                        choices.push(candidate);
                    }
                }
                choices.sort();
                choices.truncate(100);
                Ok(json!(choices))
            }
            "read" => read(&session, &path, &connection.file_target).await,
            "save" => save(&session, &connection, &path, args).await,
            "create" => {
                let label = field(args, "name")?;
                valid_name(label)?;
                let target = join(&path, label);
                if args["directory"] == true {
                    session
                        .create_dir(target.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                } else {
                    session
                        .open_with_flags(
                            target.clone(),
                            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                        )
                        .await
                        .map_err(|e| e.to_string())?
                        .shutdown()
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(json!({"path":target}))
            }
            "rename" => {
                let label = field(args, "name")?;
                valid_name(label)?;
                let target = join(parent(&path), label);
                if target != path {
                    if session
                        .try_exists(target.clone())
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        return Err("目标名称已经存在".into());
                    }
                    session
                        .rename(path.clone(), target.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(json!({"path":target}))
            }
            "move" => move_entry(&session, &path, field(args, "target")?).await,
            "delete" => delete_entry(service, profile, &session, connection.as_ref(), &path).await,
            _ => Err("不支持的文件操作".into()),
        };
        if result.is_err() {
            self.sessions.lock().unwrap().remove(profile);
        }
        result
    }
}

// Resolve the parent only: moving/deleting a symlink acts on the link itself.
async fn entry_path(session: &SftpSession, path: &str) -> Result<String, String> {
    valid_path(path)?;
    let path = path.trim_end_matches('/');
    valid_name(name(path))?;
    let directory = session
        .canonicalize(parent(path))
        .await
        .map_err(|e| e.to_string())?;
    Ok(join(&directory, name(path)))
}

async fn move_entry(session: &SftpSession, path: &str, target: &str) -> Result<Value, String> {
    let source = entry_path(session, path).await?;
    valid_path(target)?;
    let target = session
        .canonicalize(target)
        .await
        .map_err(|e| e.to_string())?;
    if !session
        .metadata(target.clone())
        .await
        .map_err(|e| e.to_string())?
        .is_dir()
    {
        return Err("移动目标必须是文件夹".into());
    }
    let metadata = session
        .symlink_metadata(source.clone())
        .await
        .map_err(|e| e.to_string())?;
    if metadata.is_dir() && (target == source || target.starts_with(&format!("{source}/"))) {
        return Err("不能将文件夹移动到自身或其子目录".into());
    }
    let destination = join(&target, name(&source));
    if source != destination {
        match session.symlink_metadata(destination.clone()).await {
            Ok(_) => return Err("目标名称已经存在，移动未执行".into()),
            Err(russh_sftp::client::error::Error::Status(status))
                if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile => {}
            Err(error) => return Err(error.to_string()),
        }
        // Standard SFTP rename refuses existing destinations; never overwrite.
        session
            .rename(source, destination.clone())
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(json!({"path":destination}))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn remote_delete_dir_command(path: &str, parent_dir: &str) -> String {
    let script = format!(
        "target={target}\nparent={parent}\nreal_parent=$(CDPATH= cd -P -- \"$parent\" 2>/dev/null && pwd -P) || exit 42\n[ \"$real_parent\" = \"$parent\" ] || exit 43\n[ -L \"$target\" ] && exit 43\n[ -d \"$target\" ] || exit 44\nprintf '__LION_RM_START__\\n'\nrm -rf -- \"$target\"\n",
        target = shell_quote(path),
        parent = shell_quote(parent_dir),
    );
    format!("sh -c {}", shell_quote(&script))
}

async fn try_exec_delete_dir(executor: &dyn Executor, path: &str) -> Option<Result<(), String>> {
    let command = remote_delete_dir_command(path, parent(path));
    let output = executor.exec(&command, DELETE_EXEC_TIMEOUT, 16 * 1024).await.ok()?;
    if output.exit_code == Some(43) {
        return Some(Err("目录路径已改变，请刷新后重试".into()));
    }
    if !output.stdout.contains("__LION_RM_START__") {
        return None;
    }
    if output.exit_code == Some(0) {
        Some(Ok(()))
    } else {
        let detail = output.stderr.trim();
        Some(Err(if detail.is_empty() {
            "删除目录失败".to_string()
        } else {
            detail.to_string()
        }))
    }
}

async fn delete_dir_sftp(
    service: &Service,
    profile: &str,
    requested_path: &str,
    session: &Arc<SftpSession>,
    root: &str,
) -> Result<(), String> {
    let mut pending_dirs = vec![root.to_owned()];
    let mut files = Vec::new();
    let mut dirs = Vec::new();

    while let Some(dir) = pending_dirs.pop() {
        // Re-verify each directory's canonical path once so symlink swaps cannot escape.
        if entry_path(session, &dir).await? != dir {
            return Err("目录路径已改变，请刷新后重试".into());
        }
        for entry in session
            .read_dir(dir.clone())
            .await
            .map_err(|e| e.to_string())?
        {
            let label = entry.file_name();
            valid_name(&label)?;
            let child = join(&dir, &label);
            let metadata = entry.metadata();
            if metadata.is_dir() && !metadata.is_symlink() {
                pending_dirs.push(child);
            } else {
                files.push(child);
            }
            if files.len() + dirs.len() + pending_dirs.len() >= DELETE_SCAN_LIMIT {
                return Err("目录项目过多，请使用终端或分批删除".into());
            }
        }
        dirs.push(dir);
    }

    let total = files.len() + dirs.len();
    let mut completed = 0usize;
    let mut last_emit = Instant::now() - Duration::from_millis(100);
    let emit_progress = |done: usize, force: bool, last: &mut Instant| {
        if force || last.elapsed() >= Duration::from_millis(80) {
            *last = Instant::now();
            service.file_event(json!({
                "deleteProgress": {
                    "profileId": profile,
                    "path": requested_path,
                    "done": done,
                    "total": total,
                }
            }));
        }
    };

    emit_progress(0, true, &mut last_emit);

    let mut file_iter = files.into_iter();
    let mut set = JoinSet::new();
    for _ in 0..DELETE_CONCURRENCY {
        let Some(file) = file_iter.next() else {
            break;
        };
        let session = session.clone();
        set.spawn(async move { session.remove_file(file).await.map_err(|e| e.to_string()) });
    }
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {
                completed += 1;
                emit_progress(completed, false, &mut last_emit);
            }
            Ok(Err(error)) => {
                set.abort_all();
                return Err(error);
            }
            Err(error) => {
                set.abort_all();
                return Err(error.to_string());
            }
        }
        if let Some(file) = file_iter.next() {
            let session = session.clone();
            set.spawn(async move { session.remove_file(file).await.map_err(|e| e.to_string()) });
        }
    }

    for dir in dirs.into_iter().rev() {
        session.remove_dir(dir).await.map_err(|e| e.to_string())?;
        completed += 1;
        emit_progress(completed, completed == total, &mut last_emit);
    }

    Ok(())
}

async fn delete_entry(
    service: &Service,
    profile: &str,
    session: &Arc<SftpSession>,
    connection: &Connection,
    requested_path: &str,
) -> Result<Value, String> {
    let path = entry_path(session, requested_path).await?;
    if path == "/" || path == "." || path.is_empty() {
        return Err("不能删除根目录".into());
    }
    let metadata = session
        .symlink_metadata(path.clone())
        .await
        .map_err(|e| e.to_string())?;
    if !metadata.is_dir() {
        session
            .remove_file(path.clone())
            .await
            .map_err(|e| e.to_string())?;
        return Ok(json!({"path": path}));
    }
    if let Some(outcome) = try_exec_delete_dir(connection, &path).await {
        outcome?;
        return Ok(json!({"path": path}));
    }
    delete_dir_sftp(service, profile, requested_path, session, &path).await?;
    Ok(json!({"path": path}))
}

async fn list(session: &SftpSession, path: &str) -> Result<Value, String> {
    let path = session
        .canonicalize(path)
        .await
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for entry in session
        .read_dir(path.clone())
        .await
        .map_err(|e| e.to_string())?
    {
        let label = entry.file_name();
        if valid_name(&label).is_err() {
            continue;
        }
        let metadata = entry.metadata();
        let entry_path = join(&path, &label);
        let directory = metadata.is_dir()
            || metadata.is_symlink()
                && session
                    .metadata(entry_path.clone())
                    .await
                    .is_ok_and(|m| m.is_dir());
        entries.push(json!({"name":label,"path":entry_path,"directory":directory,"symlink":metadata.is_symlink(),"size":metadata.size,"modified":metadata.mtime}));
    }
    entries.sort_by(|a, b| {
        b["directory"]
            .as_bool()
            .cmp(&a["directory"].as_bool())
            .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Ok(json!({"path":path,"entries":entries}))
}

async fn bytes(session: &SftpSession, path: &str, limit: u64) -> Result<Vec<u8>, String> {
    let metadata = session.metadata(path).await.map_err(|e| e.to_string())?;
    if !metadata.is_regular() {
        return Err("只能打开普通文件".into());
    }
    if metadata.size.is_some_and(|size| size > limit) {
        return Err("文件超过预览大小限制，请下载后打开".into());
    }
    let file = session.open(path).await.map_err(|e| e.to_string())?;
    let mut result = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut result)
        .await
        .map_err(|e| e.to_string())?;
    if result.len() as u64 > limit {
        return Err("文件超过预览大小限制，请下载后打开".into());
    }
    Ok(result)
}
fn image_type(data: &[u8], path: &str) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if data.starts_with(b"BM") {
        Some("image/bmp")
    } else if data.starts_with(b"\0\0\x01\0") {
        Some("image/x-icon")
    } else if path.to_ascii_lowercase().ends_with(".svg")
        && std::str::from_utf8(data).is_ok_and(|s| s.contains("<svg"))
    {
        Some("image/svg+xml")
    } else {
        None
    }
}
fn decode(data: &[u8]) -> Result<(String, &'static str), String> {
    if data.starts_with(b"\xff\xfe") || data.starts_with(b"\xfe\xff") {
        if data.len() % 2 != 0 {
            return Err("UTF-16 文件长度无效".into());
        }
        let le = data.starts_with(b"\xff\xfe");
        let words: Vec<_> = data[2..]
            .chunks_exact(2)
            .map(|p| {
                if le {
                    u16::from_le_bytes([p[0], p[1]])
                } else {
                    u16::from_be_bytes([p[0], p[1]])
                }
            })
            .collect();
        return String::from_utf16(&words)
            .map(|s| (s, if le { "utf16le" } else { "utf16be" }))
            .map_err(|_| "无法解码文本，请下载后打开".into());
    }
    if data.contains(&0) {
        return Err("二进制文件，请下载后打开".into());
    }
    let (content, encoding) = if data.starts_with(b"\xef\xbb\xbf") {
        (&data[3..], "utf8bom")
    } else {
        (data, "utf8")
    };
    String::from_utf8(content.to_vec())
        .map(|s| (s, encoding))
        .map_err(|_| "文本编码不受支持，请下载后打开".into())
}
async fn read(session: &SftpSession, path: &str, target: &str) -> Result<Value, String> {
    let data = bytes(session, path, PREVIEW_LIMIT).await?;
    if let Some(mime) = image_type(&data, path) {
        return Ok(
            json!({"kind":"image","data":format!("data:{mime};base64,{}",STANDARD.encode(&data)),"size":data.len()}),
        );
    }
    if data.len() > TEXT_LIMIT {
        return Err("文本超过 5 MiB 编辑限制，请下载后打开".into());
    }
    let (text, encoding) = decode(&data)?;
    Ok(
        json!({"kind":"text","text":text,"encoding":encoding,"revision":editor_revision(target, &data),"size":data.len()}),
    )
}
pub fn encode_text(text: &str, encoding: &str) -> Result<Vec<u8>, String> {
    let data: Vec<u8> = match encoding {
        "utf8" => text.as_bytes().to_vec(),
        "utf8bom" => [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
        "utf16le" => b"\xff\xfe"
            .iter()
            .copied()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect(),
        "utf16be" => b"\xfe\xff"
            .iter()
            .copied()
            .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
            .collect(),
        _ => return Err("文本编码不受支持".into()),
    };
    Ok(data)
}
async fn save(
    session: &SftpSession,
    connection: &Connection,
    path: &str,
    args: &Value,
) -> Result<Value, String> {
    let (_, expected) = field(args, "revision")?
        .split_once(':')
        .filter(|(target, _)| *target == connection.file_target)
        .ok_or("无法确认草稿属于当前 SSH 目标，请连接原服务器或另存本地副本")?;
    let text = field(args, "text")?;
    // UTF-16 text can expand by 3/2 in the UTF-8 JSON request. The encoded
    // file size below remains the actual editing limit for every encoding.
    if text.len() > TEXT_LIMIT * 3 / 2 {
        return Err("文本超过 5 MiB 编辑限制".into());
    }
    let data = encode_text(text, field(args, "encoding")?)?;
    if data.len() > TEXT_LIMIT {
        return Err("编码后的文本超过 5 MiB 编辑限制".into());
    }
    if digest(&bytes(session, path, TEXT_LIMIT as u64).await?) != expected {
        return Err("服务器上的文件已被修改，请重新打开文件后合并修改".into());
    }
    // Resolve a symlink before replacing, preserving the link itself.
    let target = session
        .canonicalize(path)
        .await
        .map_err(|e| e.to_string())?;
    let metadata = session
        .metadata(target.clone())
        .await
        .map_err(|e| e.to_string())?;
    let temp = join(
        parent(&target),
        &format!(".lion-edit-{}", uuid::Uuid::new_v4()),
    );
    let outcome = async {
        let mut file = session
            .open_with_flags_and_attributes(
                temp.clone(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                russh_sftp::protocol::FileAttributes {
                    permissions: metadata.permissions,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        file.write_all(&data).await.map_err(|e| e.to_string())?;
        file.shutdown().await.map_err(|e| e.to_string())?;
        if digest(&bytes(session, &target, TEXT_LIMIT as u64).await?) != expected {
            return Err("保存期间远程文件发生变化，请重新打开后合并修改".into());
        }
        connection
            .replace_sftp(&temp, &target)
            .await
            .map_err(|e| format!("无法安全替换文件，原文件已保留：{e}"))?;
        Ok(json!({"revision":editor_revision(&connection.file_target, &data),"size":data.len()}))
    }
    .await;
    if outcome.is_err() {
        let _ = session.remove_file(temp).await;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::CommandOutput;
    use async_trait::async_trait;

    struct StubExecutor(Result<CommandOutput, String>);

    #[test]
    fn draft_owner_tracks_login_route_but_ignores_labels_and_credentials() {
        let profile = json!({
            "id":"alpha","host":"server","username":"alice","port":22,"name":"Box",
            "jumpHosts":[{"host":"gateway","username":"bob","port":2200}]
        });
        let owner = editor_target(&profile);
        for (key, value) in [
            ("host", json!("other")),
            ("port", json!(2222)),
            ("username", json!("eve")),
            ("id", json!("beta")),
            ("jumpHosts", json!([])),
        ] {
            let mut changed = profile.clone();
            changed[key] = value;
            assert_ne!(editor_target(&changed), owner, "{key}");
        }
        for (key, value) in [
            ("host", json!("other")),
            ("port", json!(2222)),
            ("username", json!("eve")),
        ] {
            let mut changed = profile.clone();
            changed["jumpHosts"][0][key] = value;
            assert_ne!(editor_target(&changed), owner, "jump host {key}");
        }
        let mut changed = profile;
        changed["name"] = json!("Other");
        changed["keyPath"] = json!("new-key");
        changed["jumpHosts"][0]["name"] = json!("Other gateway");
        assert_eq!(editor_target(&changed), owner);
    }

    #[test]
    fn local_draft_copy_preserves_original_encoding_and_mixed_line_breaks() {
        let source = "草稿\r\ntest\rline\n";
        for format in ["utf8", "utf8bom", "utf16le", "utf16be"] {
            let encoded = encode_text(source, format).unwrap();
            let (text, encoding) = decode(&encoded).unwrap();
            assert_eq!(text, source);
            assert_eq!(encoding, format);
        }
        assert!(encode_text(source, "unknown").is_err());
    }

    #[async_trait]
    impl Executor for StubExecutor {
        async fn exec(&self, _command: &str, _timeout: Duration, _max_output: usize) -> Result<CommandOutput, String> {
            self.0.clone()
        }
    }

    #[test]
    fn path_and_encoding_validation() {
        for name in ["", ".", "..", "a/b", "a\0b"] {
            assert!(valid_name(name).is_err());
        }
        assert!(valid_name("中文 ' $(x).py").is_ok());
        assert_eq!(join("/", "data"), "/data");
        assert_eq!(parent("/a"), "/");
        assert_eq!(
            decode(b"\xef\xbb\xbfhello\r\n").unwrap(),
            ("hello\r\n".into(), "utf8bom")
        );
        assert_eq!(decode(b"\xff\xfeA\0").unwrap(), ("A".into(), "utf16le"));
        assert!(decode(b"\0binary").is_err());
    }

    #[test]
    fn shell_delete_command_safely_quotes_special_paths() {
        let cmd = remote_delete_dir_command("/home/user/中文 ' $(rm) -rf", "/home/user");
        assert!(cmd.starts_with("sh -c '"));
        assert!(cmd.contains("rm -rf -- \"$target\""));
        assert!(cmd.contains("__LION_RM_START__"));
    }

    #[tokio::test]
    async fn try_exec_delete_dir_handles_success_errors_and_fallback() {
        let ok_exec = StubExecutor(Ok(CommandOutput {
            stdout: "__LION_RM_START__\n".into(),
            stderr: String::new(),
            exit_code: Some(0),
        }));
        assert!(matches!(try_exec_delete_dir(&ok_exec, "/data/run").await, Some(Ok(()))));

        let symlink_exec = StubExecutor(Ok(CommandOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(43),
        }));
        let err = try_exec_delete_dir(&symlink_exec, "/data/run").await.unwrap().unwrap_err();
        assert!(err.contains("刷新后重试"));

        let perm_exec = StubExecutor(Ok(CommandOutput {
            stdout: "__LION_RM_START__\n".into(),
            stderr: "rm: permission denied\n".into(),
            exit_code: Some(1),
        }));
        assert!(try_exec_delete_dir(&perm_exec, "/data/run").await.unwrap().unwrap_err().contains("permission denied"));

        let rejected_exec = StubExecutor(Err("channel rejected".into()));
        assert!(try_exec_delete_dir(&rejected_exec, "/data/run").await.is_none());

        let no_marker_exec = StubExecutor(Ok(CommandOutput {
            stdout: String::new(),
            stderr: "'sh' is not recognized".into(),
            exit_code: Some(1),
        }));
        assert!(try_exec_delete_dir(&no_marker_exec, "/data/run").await.is_none());
    }
}
