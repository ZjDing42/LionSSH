//! Bounded streaming transfers, with owned partial files, contiguous ACK tracking, and cross-restart resume.
use crate::{
    files::{self, field},
    service::Service,
    ssh::TransferSftp,
};
use russh_sftp::{
    client::error::Error as SftpError,
    protocol::{FileAttributes, OpenFlags, Packet, SftpHandle, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::{SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, Notify, Semaphore},
    task::JoinHandle,
};

const CHUNK: usize = 256 * 1024;
const MAX_IN_FLIGHT: usize = 64;
const REOPEN: &str = "\0resume";
const SHUTDOWN: &str = "\0shutdown";
const FULL_HASH_LIMIT: u64 = 16 * 1024 * 1024;
const SAMPLE_WINDOW: u64 = 1024 * 1024;
const PERSIST_INTERVAL: Duration = Duration::from_secs(3);
const PERSIST_BYTES: u64 = 16 * 1024 * 1024;
const PERSIST_VERSION: u32 = 1;
const CHANGED_TARGET: &str = "SSH 目标已变化，请重新连接原服务器后继续，或取消并重新传输";
pub(crate) const EXPIRED_DRAG: &str = "SSH 目标已变化，请取消任务后重新拖出";
const UNKNOWN_TARGET: &str = "无法确认旧任务的 SSH 目标，请取消并重新传输";
const MAX_JOBS: usize = 512;
const ROOTS_PER_BATCH: usize = 256;

// Keep small selections individually controllable. For larger selections use
// the existing multi-step directory worker, without exceeding queue capacity.
fn roots_per_job(count: usize, available: usize) -> Result<usize, String> {
    if count == 0 {
        return Err("传输来源无效".into());
    }
    if available == 0 {
        return Err("传输记录已满，请清除已完成任务".into());
    }
    if count <= ROOTS_PER_BATCH && count <= available {
        return Ok(1);
    }
    let jobs = count.div_ceil(ROOTS_PER_BATCH).min(available);
    Ok(count.div_ceil(jobs))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Location {
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_target: Option<String>,
    pub path: String,
}
impl Location {
    // Capture the authenticated route before the first await. A native drag
    // may already have bound its source before the OS requested the bytes.
    pub(crate) fn bind<'a>(
        service: &Service,
        locations: impl IntoIterator<Item = &'a mut Self>,
    ) -> Result<(), String> {
        let mut routes = HashMap::new();
        for location in locations {
            let Some(id) = &location.profile_id else { continue };
            if !routes.contains_key(id) {
                routes.insert(id.clone(), service.file_connection(id)?.file_target.clone());
            }
            let route = &routes[id];
            if location.file_target.as_ref().is_some_and(|old| old != route) {
                return Err(CHANGED_TARGET.into());
            }
            location.file_target = Some(route.clone());
        }
        Ok(())
    }
    pub(crate) fn check(&self, connection: &crate::ssh::Connection) -> Result<(), &'static str> {
        match &self.file_target {
            None => Err(UNKNOWN_TARGET),
            Some(target) if *target != connection.file_target => Err(CHANGED_TARGET),
            Some(_) => Ok(()),
        }
    }
    fn bound(&self) -> bool {
        self.profile_id.is_none() || self.file_target.is_some()
    }
    pub(crate) fn public(&self) -> Value {
        json!({"profileId": self.profile_id, "path": self.path})
    }
    pub(crate) fn child(&self, name: &str) -> Result<Self, String> {
        files::valid_name(name)?;
        let path = if self.profile_id.is_some() {
            files::join(&self.path, name)
        } else {
            let mut components = Path::new(name).components();
            if !matches!(components.next(), Some(std::path::Component::Normal(_)))
                || components.next().is_some()
                || cfg!(windows)
                    && (name.contains([':', '\\', '*', '?', '"', '<', '>', '|'])
                        || name.ends_with(['.', ' ']))
            {
                return Err(format!("本地系统不支持这个文件名：{name}"));
            }
            Path::new(&self.path)
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        Ok(Self {
            profile_id: self.profile_id.clone(),
            file_target: self.file_target.clone(),
            path,
        })
    }
    pub(crate) fn name(&self) -> Result<String, String> {
        if self.profile_id.is_some() {
            Ok(files::name(&self.path).into())
        } else {
            Path::new(&self.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .ok_or("无法传输文件系统根目录".into())
        }
    }
    fn parent(&self) -> Self {
        Self {
            profile_id: self.profile_id.clone(),
            file_target: self.file_target.clone(),
            path: if self.profile_id.is_some() {
                files::parent(&self.path).into()
            } else {
                Path::new(&self.path)
                    .parent()
                    .unwrap_or(Path::new(&self.path))
                    .to_string_lossy()
                    .into_owned()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stamp {
    size: u64,
    modified: Option<u64>,
    kind: u8,
}
#[derive(Clone)]
enum Disk {
    Local,
    Remote(Arc<TransferSftp>),
}
fn stamp_from_attrs(attrs: &FileAttributes) -> Stamp {
    Stamp {
        size: attrs.size.unwrap_or(0),
        modified: attrs.mtime.map(u64::from),
        kind: if attrs.is_symlink() {
            2
        } else if attrs.is_dir() {
            1
        } else if attrs.is_regular() {
            0
        } else {
            3
        },
    }
}
impl Disk {
    async fn connect(service: &Arc<Service>, at: &Location) -> Result<Self, String> {
        files::valid_path(&at.path)?;
        if let Some(id) = &at.profile_id {
            let connection = service.file_connection(id)?;
            at.check(&connection)?;
            Ok(Self::Remote(
                service.files.transfer_session(service, id, connection).await?,
            ))
        } else {
            if !Path::new(&at.path).is_absolute() {
                return Err("本地路径必须是绝对路径".into());
            }
            Ok(Self::Local)
        }
    }
    async fn canonical(&self, path: &str) -> Result<String, String> {
        match self {
            Self::Local => fs::canonicalize(path)
                .await
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string()),
            Self::Remote(t) => t
                .raw
                .realpath(path)
                .await
                .map_err(|e| e.to_string())?
                .files
                .into_iter()
                .next()
                .map(|f| f.filename)
                .ok_or_else(|| "服务器未返回规范路径".into()),
        }
    }
    async fn stat(&self, path: &str) -> Result<Option<Stamp>, String> {
        match self {
            Self::Local => match fs::symlink_metadata(path).await {
                Ok(m) => Ok(Some(Stamp {
                    size: m.len(),
                    modified: m
                        .modified()
                        .ok()
                        .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
                        .map(|v| v.as_nanos().min(u64::MAX as u128) as u64),
                    kind: if m.is_symlink() {
                        2
                    } else if m.is_dir() {
                        1
                    } else if m.is_file() {
                        0
                    } else {
                        3
                    },
                })),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            Self::Remote(t) => match t.raw.lstat(path).await {
                Ok(m) => Ok(Some(stamp_from_attrs(&m.attrs))),
                Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => Ok(None),
                Err(e) => Err(e.to_string()),
            },
        }
    }
    async fn list(&self, path: &str) -> Result<Vec<String>, String> {
        match self {
            Self::Local => {
                let mut directory = fs::read_dir(path).await.map_err(|e| e.to_string())?;
                let mut names = Vec::new();
                while let Some(entry) = directory.next_entry().await.map_err(|e| e.to_string())? {
                    names.push(
                        entry
                            .file_name()
                            .into_string()
                            .map_err(|_| "文件名不是有效的 Unicode")?,
                    );
                }
                Ok(names)
            }
            Self::Remote(t) => {
                let handle = t.raw.opendir(path).await.map_err(|e| e.to_string())?.handle;
                let mut names = Vec::new();
                let mut read_error = None;
                loop {
                    match t.raw.readdir(handle.as_bytes()).await {
                        Ok(batch) => {
                            for entry in batch.files {
                                if !matches!(entry.filename.as_str(), "." | "..") {
                                    names.push(entry.filename);
                                }
                            }
                        }
                        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                            break;
                        }
                        Err(err) => {
                            read_error = Some(err.to_string());
                            break;
                        }
                    }
                }
                let _ = t.raw.close(handle).await;
                if let Some(err) = read_error {
                    return Err(err);
                }
                Ok(names)
            }
        }
    }
    async fn mkdir(&self, path: &str) -> Result<(), String> {
        if let Some(m) = self.stat(path).await? {
            return if m.kind == 1 {
                Ok(())
            } else {
                Err("目标目录被文件或符号链接占用".into())
            };
        }
        match self {
            Self::Local => fs::create_dir(path).await.map_err(|e| e.to_string()),
            Self::Remote(t) => t
                .raw
                .mkdir(path, FileAttributes::empty())
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
        }
    }
    async fn remove_or_missing(&self, path: &str) -> Result<(), String> {
        match self {
            Self::Local => match fs::remove_file(path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            },
            Self::Remote(t) => match t.raw.remove(path).await {
                Ok(_) => Ok(()),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            },
        }
    }
    async fn truncate_existing(&self, path: &str, size: u64) -> Result<(), String> {
        match self {
            Self::Local => {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .await
                    .map_err(|e| e.to_string())?;
                file.set_len(size).await.map_err(|e| e.to_string())?;
                file.sync_data().await.map_err(|e| e.to_string())
            }
            Self::Remote(t) => {
                let handle = t
                    .raw
                    .open(path, OpenFlags::WRITE, FileAttributes::empty())
                    .await
                    .map_err(|e| e.to_string())?
                    .handle;
                let res = t
                    .raw
                    .fsetstat(
                        handle.as_bytes(),
                        FileAttributes {
                            size: Some(size),
                            ..FileAttributes::empty()
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let _ = t.raw.close(handle).await;
                res
            }
        }
    }
    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), String> {
        match self {
            Self::Local => {
                if !replace {
                    #[cfg(windows)]
                    {
                        let from_path = from.to_owned();
                        let to_path = to.to_owned();
                        return tokio::task::spawn_blocking(move || {
                            use std::os::windows::ffi::OsStrExt;
                            use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
                            let from_w: Vec<u16> = std::ffi::OsStr::new(&from_path)
                                .encode_wide()
                                .chain(Some(0))
                                .collect();
                            let to_w: Vec<u16> = std::ffi::OsStr::new(&to_path)
                                .encode_wide()
                                .chain(Some(0))
                                .collect();
                            let ok = unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), 0) };
                            if ok != 0 {
                                Ok(())
                            } else {
                                let err = std::io::Error::last_os_error();
                                if err.kind() == std::io::ErrorKind::AlreadyExists {
                                    Err("目标文件已存在，原文件未替换".into())
                                } else {
                                    Err(err.to_string())
                                }
                            }
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    }
                    #[cfg(not(windows))]
                    {
                        let is_symlink = fs::symlink_metadata(from)
                            .await
                            .map(|m| m.is_symlink())
                            .unwrap_or(false);
                        if is_symlink {
                            let target_link = fs::read_link(from).await.map_err(|e| e.to_string())?;
                            return match fs::symlink(target_link, to).await {
                                Ok(()) => {
                                    let _ = fs::remove_file(from).await;
                                    Ok(())
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                    Err("目标文件已存在，原文件未替换".into())
                                }
                                Err(e) => Err(e.to_string()),
                            };
                        }
                        return match fs::hard_link(from, to).await {
                            Ok(()) => {
                                let _ = fs::remove_file(from).await;
                                Ok(())
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                Err("目标文件已存在，原文件未替换".into())
                            }
                            Err(e) => Err(e.to_string()),
                        };
                    }
                }
                fs::rename(from, to).await.map_err(|e| e.to_string())
            }
            Self::Remote(t) => {
                if replace {
                    if !t.posix_rename {
                        return Err("服务器不支持安全替换文件，原文件已保留；请选择保留两份".into());
                    }
                    let mut payload = Vec::with_capacity(8 + from.len() + to.len());
                    for path in [from, to] {
                        payload.extend_from_slice(&(path.len() as u32).to_be_bytes());
                        payload.extend_from_slice(path.as_bytes());
                    }
                    match t
                        .raw
                        .extended("posix-rename@openssh.com", payload)
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        Packet::Status(status) if status.status_code == StatusCode::Ok => Ok(()),
                        Packet::Status(status) => Err(status.error_message),
                        _ => Err("服务器返回了无效的文件替换响应".into()),
                    }
                } else {
                    t.raw.rename(from, to).await.map(|_| ()).map_err(|e| e.to_string())
                }
            }
        }
    }
    async fn link_target(&self, path: &str) -> Result<String, String> {
        match self {
            Self::Local => fs::read_link(path)
                .await
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string()),
            Self::Remote(t) => t
                .raw
                .readlink(path)
                .await
                .map_err(|e| e.to_string())?
                .files
                .into_iter()
                .next()
                .map(|f| f.filename)
                .ok_or_else(|| "服务器未返回符号链接目标".into()),
        }
    }
    async fn symlink(&self, target: &str, path: &str, directory: bool) -> Result<(), String> {
        match self {
            Self::Remote(t) => t
                .raw
                .symlink(target, path)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Self::Local => {
                #[cfg(unix)]
                {
                    let _ = directory;
                    tokio::fs::symlink(target, path)
                        .await
                        .map_err(|e| e.to_string())
                }
                #[cfg(windows)]
                {
                    if directory {
                        tokio::fs::symlink_dir(target, path).await
                    } else {
                        tokio::fs::symlink_file(target, path).await
                    }
                    .map_err(|e| e.to_string())
                }
            }
        }
    }
}

enum RangeReader {
    Local(fs::File),
    Remote {
        sftp: Arc<TransferSftp>,
        handle: SftpHandle,
        closed: bool,
    },
    #[cfg(test)]
    Memory(Vec<u8>),
}
impl RangeReader {
    async fn open(disk: &Disk, path: &str) -> Result<Self, String> {
        match disk {
            Disk::Local => Ok(Self::Local(
                fs::File::open(path).await.map_err(|e| e.to_string())?,
            )),
            Disk::Remote(t) => {
                let handle = t
                    .raw
                    .open(path, OpenFlags::READ, FileAttributes::empty())
                    .await
                    .map_err(|e| e.to_string())?
                    .handle;
                Ok(Self::Remote {
                    sftp: t.clone(),
                    handle,
                    closed: false,
                })
            }
        }
    }
    async fn hash_windows(&mut self, windows: &[(u64, u64)], job: &Job) -> Result<Vec<u8>, String> {
        let mut hash = Sha256::new();
        match self {
            Self::Local(file) => {
                let mut buffer = vec![0u8; CHUNK];
                for &(offset, len) in windows {
                    file.seek(SeekFrom::Start(offset))
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut remaining = len;
                    while remaining > 0 {
                        job.check_active()?;
                        let cap = remaining.min(CHUNK as u64) as usize;
                        let count = file
                            .read(&mut buffer[..cap])
                            .await
                            .map_err(|e| e.to_string())?;
                        if count == 0 {
                            return Err("续传文件长度不匹配".into());
                        }
                        hash.update(&buffer[..count]);
                        remaining -= count as u64;
                    }
                }
            }
            Self::Remote { sftp, handle, .. } => {
                let mut effective_read_len = sftp.read_len.max(1) as u64;
                for &(offset, len) in windows {
                    // Request strictly [offset, offset + len) without speculative read-ahead past the window.
                    let mut cursor = offset;
                    let mut submitted = offset;
                    let end = offset + len;
                    let mut queue: VecDeque<(u64, u64, JoinHandle<Result<Vec<u8>, String>>)> =
                        VecDeque::new();
                    while cursor < end {
                        while submitted < end && queue.len() < MAX_IN_FLIGHT {
                            job.check_active()?;
                            let req_len = (end - submitted).min(effective_read_len) as u32;
                            let raw = sftp.raw.clone();
                            let h = handle.clone();
                            let off = submitted;
                            let task = tokio::spawn(async move {
                                match raw.read(h, off, req_len).await {
                                    Ok(data) => Ok(data.data),
                                    Err(SftpError::Status(status))
                                        if status.status_code == StatusCode::Eof =>
                                    {
                                        Ok(Vec::new())
                                    }
                                    Err(e) => Err(e.to_string()),
                                }
                            });
                            queue.push_back((off, req_len as u64, task));
                            submitted += req_len as u64;
                        }
                        let Some((off, req_len, task)) = queue.pop_front() else {
                            break;
                        };
                        job.check_active()?;
                        if off != cursor {
                            continue;
                        }
                        let data = task.await.map_err(|e| e.to_string())??;
                        if data.is_empty() {
                            return Err("续传文件长度不匹配".into());
                        }
                        let got = (data.len() as u64).min(end - cursor);
                        hash.update(&data[..got as usize]);
                        cursor += got;
                        if got < req_len && cursor < end {
                            effective_read_len = effective_read_len.min(got.max(1));
                            let gap_end = (off + req_len).min(end);
                            while cursor < gap_end {
                                job.check_active()?;
                                let chunk = (gap_end - cursor).min(effective_read_len) as u32;
                                let gap_data =
                                    match sftp.raw.read(handle.as_bytes(), cursor, chunk).await {
                                        Ok(data) => data.data,
                                        Err(SftpError::Status(status))
                                            if status.status_code == StatusCode::Eof =>
                                        {
                                            Vec::new()
                                        }
                                        Err(e) => return Err(e.to_string()),
                                    };
                                if gap_data.is_empty() {
                                    return Err("续传文件长度不匹配".into());
                                }
                                let gap_got = (gap_data.len() as u64).min(gap_end - cursor);
                                hash.update(&gap_data[..gap_got as usize]);
                                cursor += gap_got;
                                if gap_got < chunk as u64 {
                                    effective_read_len = effective_read_len.min(gap_got.max(1));
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(test)]
            Self::Memory(bytes) => {
                for &(offset, len) in windows {
                    let end = offset.checked_add(len).ok_or("续传文件长度不匹配")?;
                    let slice = bytes
                        .get(offset as usize..end as usize)
                        .ok_or("续传文件长度不匹配")?;
                    hash.update(slice);
                }
            }
        }
        Ok(hash.finalize().to_vec())
    }
    async fn close(mut self) {
        if let Self::Remote {
            sftp,
            handle,
            closed,
        } = &mut self
        {
            if !*closed {
                *closed = true;
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    sftp.raw.close(std::mem::take(handle)),
                )
                .await;
            }
        }
    }
}
impl Drop for RangeReader {
    fn drop(&mut self) {
        if let Self::Remote {
            sftp,
            handle,
            closed,
        } = self
        {
            if !*closed {
                *closed = true;
                let raw = sftp.raw.clone();
                let handle = std::mem::take(handle);
                tokio::spawn(async move {
                    let _ = raw.close(handle).await;
                });
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    source: Location,
    target: Location,
    stamp: Stamp,
    offset: u64,
    part: Option<Location>,
    approved: bool,
    baseline: Option<Stamp>,
    skipped: bool,
    #[serde(default)]
    finalizing: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    // Before the scan completes these roots are needed for resume. Afterwards
    // the remaining steps alone are authoritative, as with a single folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_roots: Vec<(Location, Location)>,
    steps: Vec<Step>,
    index: usize,
    completed: u64,
    skipped: u64,
    prepared: bool,
}
impl Plan {
    fn to_persisted(&self) -> Self {
        let start = self.index.min(self.steps.len());
        Self {
            extra_roots: self.extra_roots.clone(),
            steps: self.steps[start..].to_vec(),
            index: 0,
            completed: self.completed,
            skipped: self.skipped,
            prepared: self.prepared,
        }
    }
}
#[derive(Default)]
struct Elapsed {
    accumulated: f64,
    running_since: Option<Instant>,
}
impl Elapsed {
    fn from_saved(accumulated: f64) -> Self {
        Self {
            accumulated: if accumulated.is_finite() && accumulated > 0.0 {
                accumulated
            } else {
                0.0
            },
            running_since: None,
        }
    }
    fn start(&mut self) {
        self.running_since.get_or_insert_with(Instant::now);
    }
    fn pause(&mut self) {
        if let Some(since) = self.running_since.take() {
            self.accumulated += since.elapsed().as_secs_f64();
        }
    }
    fn total(&self) -> f64 {
        self.accumulated
            + self
                .running_since
                .map_or(0.0, |since| since.elapsed().as_secs_f64())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedJob {
    id: String,
    source: Location,
    target: Location,
    batch: String,
    state: Value,
    elapsed: f64,
    plan: Plan,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedTransfers {
    version: u32,
    jobs: Vec<PersistedJob>,
    #[serde(default)]
    pending_cleanup: Vec<Location>,
}
struct JobRuntime {
    state: Value,
    elapsed: Elapsed,
    // Decisions apply only to the active prompt. Never replay an in-flight
    // answer after restart, when the target may be completely different.
    decision: Option<String>,
}
struct Job {
    id: String,
    source: Location,
    target: Location,
    batch: String,
    runtime: Mutex<JobRuntime>,
    desired: AtomicU8,
    running: AtomicBool,
    streaming: AtomicBool,
    wake: Notify,
    plan: AsyncMutex<Plan>,
    snapshot: Mutex<Plan>,
}
struct StreamingGuard<'a>(&'a AtomicBool);
impl<'a> StreamingGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}
impl Drop for StreamingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
// A native drop uses a temporary directory owned by the OS drag operation.
// Once the operation returns an error it cannot accept a resumed download.
fn mark_expired_drag(state: &mut Value) {
    if state["nativeDrop"] == true && (state["error"] == CHANGED_TARGET || state["error"] == EXPIRED_DRAG) {
        state["requiresNewDrag"] = json!(true);
        state["error"] = json!(EXPIRED_DRAG);
    }
}

// Shutdown and restart discard transient connection errors, but an unsafe
// destination still requires action until the user explicitly resumes.
fn clear_transient_error(state: &mut Value) {
    mark_expired_drag(state);
    if state["error"] != CHANGED_TARGET && state["error"] != UNKNOWN_TARGET && state["error"] != EXPIRED_DRAG {
        state["error"] = Value::Null;
    }
}

// Check both endpoints even when the first one is still offline.
fn connections_ready(service: &Service, locations: [&Location; 2]) -> Result<bool, &'static str> {
    let mut ready = true;
    for location in locations {
        if let Some(id) = &location.profile_id {
            if !location.bound() {
                return Err(UNKNOWN_TARGET);
            }
            match service.file_connection(id) {
                Ok(connection) => location.check(&connection)?,
                Err(_) => ready = false,
            }
        }
    }
    Ok(ready)
}

fn location_matches_profile(location: &Location, profile_id: &str) -> bool {
    location.profile_id.as_deref() == Some(profile_id)
}
fn job_matches_profile(job: &Job, profile_id: &str) -> bool {
    location_matches_profile(&job.source, profile_id)
        || location_matches_profile(&job.target, profile_id)
}
pub struct Transfers {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    decisions: Mutex<HashMap<String, String>>,
    pending_cleanup: Mutex<Vec<Location>>,
    cleaning_profiles: Mutex<HashMap<String, bool>>,
    workers: Mutex<HashMap<String, (u64, JoinHandle<()>)>>,
    next_worker_seq: AtomicU64,
    closing: AtomicBool,
    slots: Arc<Semaphore>,
    storage: Option<PathBuf>,
    persist_lock: Mutex<()>,
    persist_state: Mutex<(bool, bool)>,
}
impl Transfers {
    pub fn new(storage: Option<PathBuf>) -> Arc<Self> {
        let mut jobs = HashMap::new();
        let mut pending_cleanup = Vec::new();
        if let Some(path) = storage.as_deref() {
            let loaded = load_persisted(path);
            pending_cleanup = loaded.pending_cleanup.into_iter().filter(Location::bound).collect();
            for saved in loaded.jobs {
                let mut state = saved.state;
                let unknown = !saved.source.bound() || !saved.target.bound();
                let failed = !unknown && state["status"].as_str() == Some("failed");
                let status = if failed { "failed" } else { "paused" };
                state["status"] = json!(status);
                state["speed"] = json!(0);
                state["remaining"] = Value::Null;
                if unknown {
                    state["error"] = json!(UNKNOWN_TARGET);
                } else if !failed {
                    clear_transient_error(&mut state);
                }
                let elapsed = Elapsed::from_saved(saved.elapsed);
                state["elapsed"] = json!(elapsed.total());
                let snapshot = saved.plan.to_persisted();
                let job = Arc::new(Job {
                    id: saved.id.clone(),
                    source: saved.source,
                    target: saved.target,
                    batch: saved.batch,
                    runtime: Mutex::new(JobRuntime { state, elapsed, decision: None }),
                    desired: AtomicU8::new(1),
                    running: AtomicBool::new(false),
                    streaming: AtomicBool::new(false),
                    wake: Notify::new(),
                    plan: AsyncMutex::new(snapshot.clone()),
                    snapshot: Mutex::new(snapshot),
                });
                jobs.insert(saved.id, job);
            }
        }
        Arc::new(Self {
            jobs: Mutex::new(jobs),
            decisions: Mutex::new(HashMap::new()),
            pending_cleanup: Mutex::new(pending_cleanup),
            cleaning_profiles: Mutex::new(HashMap::new()),
            workers: Mutex::new(HashMap::new()),
            next_worker_seq: AtomicU64::new(1),
            closing: AtomicBool::new(false),
            slots: Arc::new(Semaphore::new(3)),
            storage,
            persist_lock: Mutex::new(()),
            persist_state: Mutex::new((false, false)),
        })
    }
    fn list_matching(&self, profile_id: Option<&str>) -> Value {
        let mut jobs: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|job| profile_id.is_none_or(|pid| job_matches_profile(job, pid)))
            .map(|j| j.runtime.lock().unwrap().state.clone())
            .collect();
        jobs.sort_by_key(|v| v["createdAt"].as_u64());
        json!(jobs)
    }
    pub fn list(&self) -> Value {
        self.list_matching(None)
    }
    pub fn list_for_profile(&self, profile_id: &str) -> Value {
        self.list_matching(Some(profile_id))
    }
    pub fn can_control(&self, job_id: &str, args: &Value, profile_id: &str) -> bool {
        let jobs = self.jobs.lock().unwrap();
        let Some(target) = jobs.get(job_id) else {
            return false;
        };
        if args["action"] == "resolve" && args["all"] == true {
            jobs.values()
                .filter(|job| job.batch == target.batch)
                .all(|job| job_matches_profile(job, profile_id))
        } else {
            job_matches_profile(target, profile_id)
        }
    }
    pub fn persist(&self) -> Result<(), String> {
        let Some(path) = self.storage.as_deref() else {
            return Ok(());
        };
        // Serialize snapshot capture and file publication under one lock so older snapshots cannot overwrite newer ones.
        let _guard = self.persist_lock.lock().unwrap();
        let active_jobs: Vec<Arc<Job>> = self.jobs.lock().unwrap().values().cloned().collect();
        let mut persisted = Vec::new();
        for job in active_jobs {
            let (mut state, elapsed) = {
                let rt = job.runtime.lock().unwrap();
                (rt.state.clone(), rt.elapsed.total())
            };
            let status = state["status"].as_str().unwrap_or("");
            if matches!(status, "completed" | "cancelled") {
                continue;
            }
            if status != "failed" {
                state["status"] = json!("paused");
                clear_transient_error(&mut state);
            }
            state["speed"] = json!(0);
            state["remaining"] = Value::Null;
            state["elapsed"] = json!(elapsed);
            let plan = job.snapshot.lock().unwrap().to_persisted();
            if let Some(fields) = state.as_object_mut() {
                fields.remove("conflictId");
            }
            persisted.push(PersistedJob {
                id: job.id.clone(),
                source: job.source.clone(),
                target: job.target.clone(),
                batch: job.batch.clone(),
                state,
                elapsed,
                plan,
            });
        }
        let pending_cleanup = self.pending_cleanup.lock().unwrap().clone();
        if persisted.is_empty() && pending_cleanup.is_empty() {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    let message = error.to_string();
                    eprintln!("删除空传输进度文件失败：{message}");
                    return Err(message);
                }
            }
            return Ok(());
        }
        let payload = PersistedTransfers {
            version: PERSIST_VERSION,
            jobs: persisted,
            pending_cleanup,
        };
        if let Err(error) = write_persisted(path, &payload) {
            eprintln!("保存传输进度失败：{error}");
            return Err(error);
        }
        Ok(())
    }
    fn request_persist(self: &Arc<Self>) {
        if self.storage.is_none() {
            return;
        }
        {
            let mut state = self.persist_state.lock().unwrap();
            state.1 = true;
            if state.0 {
                return;
            }
            state.0 = true;
        }
        let owner = self.clone();
        tokio::task::spawn_blocking(move || loop {
            {
                let mut state = owner.persist_state.lock().unwrap();
                state.1 = false;
            }
            let _ = owner.persist();
            let mut state = owner.persist_state.lock().unwrap();
            if !state.1 {
                state.0 = false;
                break;
            }
        });
    }
    async fn persist_blocking(self: &Arc<Self>) -> Result<(), String> {
        if self.storage.is_none() {
            return Ok(());
        }
        let owner = self.clone();
        tokio::task::spawn_blocking(move || owner.persist())
            .await
            .map_err(|e| format!("保存传输进度任务失败：{e}"))?
    }
    fn queue_cleanup(&self, location: Location) {
        if !location.bound() {
            return;
        }
        let mut pending = self.pending_cleanup.lock().unwrap();
        if !pending.contains(&location) {
            pending.push(location);
        }
    }
    fn cleanup_local(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let has_local = self
            .pending_cleanup
            .lock()
            .unwrap()
            .iter()
            .any(|loc| loc.profile_id.is_none());
        if !has_local {
            return;
        }
        {
            let mut cleaning = self.cleaning_profiles.lock().unwrap();
            if cleaning.get("").copied() == Some(true) {
                return;
            }
            cleaning.insert(String::new(), true);
        }
        let owner = self.clone();
        tokio::spawn(async move {
            loop {
                let targets: Vec<Location> = owner
                    .pending_cleanup
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|loc| loc.profile_id.is_none())
                    .cloned()
                    .collect();
                if targets.is_empty() || owner.closing.load(Ordering::SeqCst) {
                    break;
                }
                let mut removed = Vec::new();
                for loc in targets {
                    if owner.closing.load(Ordering::SeqCst) {
                        break;
                    }
                    if Disk::Local.remove_or_missing(&loc.path).await.is_ok() {
                        removed.push(loc);
                    }
                }
                if !removed.is_empty() {
                    {
                        let mut pending = owner.pending_cleanup.lock().unwrap();
                        pending.retain(|loc| !removed.contains(loc));
                    }
                    let _ = owner.persist_blocking().await;
                    continue;
                }
                break;
            }
            owner.cleaning_profiles.lock().unwrap().remove("");
        });
    }
    pub fn cleanup_profile(self: &Arc<Self>, service: &Arc<Service>, profile: &str) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        self.cleanup_local();
        let has_work = self
            .pending_cleanup
            .lock()
            .unwrap()
            .iter()
            .any(|loc| loc.profile_id.as_deref() == Some(profile));
        if !has_work {
            return;
        }
        {
            let mut cleaning = self.cleaning_profiles.lock().unwrap();
            if cleaning.get(profile).copied() == Some(true) {
                return;
            }
            cleaning.insert(profile.to_owned(), true);
        }
        let owner = self.clone();
        let service = service.clone();
        let profile = profile.to_owned();
        tokio::spawn(async move {
            loop {
                let targets: Vec<Location> = owner
                    .pending_cleanup
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|loc| loc.profile_id.as_deref() == Some(profile.as_str()))
                    .cloned()
                    .collect();
                if targets.is_empty() || owner.closing.load(Ordering::SeqCst) {
                    break;
                }
                let mut removed = Vec::new();
                for loc in targets {
                    if owner.closing.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(disk) = Disk::connect(&service, &loc).await {
                        if disk.remove_or_missing(&loc.path).await.is_ok() {
                            removed.push(loc);
                        }
                    }
                }
                if !removed.is_empty() {
                    {
                        let mut pending = owner.pending_cleanup.lock().unwrap();
                        pending.retain(|loc| !removed.contains(loc));
                    }
                    let _ = owner.persist_blocking().await;
                    continue;
                }
                break;
            }
            owner.cleaning_profiles.lock().unwrap().remove(&profile);
        });
    }
    pub fn resume_after_failed_update(self: &Arc<Self>) {
        self.closing.store(false, Ordering::SeqCst);
        self.cleanup_local();
    }
    pub async fn shutdown(self: &Arc<Self>) {
        let active: Vec<Arc<Job>> = {
            let jobs = self.jobs.lock().unwrap();
            self.closing.store(true, Ordering::SeqCst);
            jobs.values().cloned().collect()
        };
        for job in &active {
            if job.running.load(Ordering::SeqCst)
                && (job
                    .desired
                    .compare_exchange(0, 3, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                    || job
                        .desired
                        .compare_exchange(1, 3, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok())
            {
                job.wake.notify_one();
            }
        }
        let handles: Vec<JoinHandle<()>> = self
            .workers
            .lock()
            .unwrap()
            .drain()
            .map(|(_, (_, handle))| handle)
            .collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        for handle in handles {
            let abort_handle = handle.abort_handle();
            if tokio::time::timeout_at(deadline, handle).await.is_err() {
                abort_handle.abort();
            }
        }
        for job in &active {
            let was_running = job.running.swap(false, Ordering::SeqCst);
            if job.desired.load(Ordering::SeqCst) == 2 {
                let parts: Vec<Location> = job
                    .snapshot
                    .lock()
                    .unwrap()
                    .steps
                    .iter()
                    .filter_map(|s| s.part.clone())
                    .collect();
                for part in parts {
                    self.queue_cleanup(part);
                }
                let mut rt = job.runtime.lock().unwrap();
                rt.elapsed.pause();
                if !matches!(
                    rt.state["status"].as_str(),
                    Some("completed" | "cancelled")
                ) {
                    rt.state["status"] = json!("cancelled");
                    rt.state["speed"] = json!(0);
                    rt.state["remaining"] = Value::Null;
                    rt.state["error"] = Value::Null;
                    rt.state["elapsed"] = json!(rt.elapsed.total());
                }
            } else if was_running {
                job.desired.store(1, Ordering::SeqCst);
                let mut rt = job.runtime.lock().unwrap();
                rt.elapsed.pause();
                if !matches!(
                    rt.state["status"].as_str(),
                    Some("completed" | "cancelled" | "failed")
                ) {
                    rt.state["status"] = json!("paused");
                    rt.state["speed"] = json!(0);
                    rt.state["remaining"] = Value::Null;
                    rt.state["elapsed"] = json!(rt.elapsed.total());
                }
            }
        }
        let _ = self.persist_blocking().await;
    }
    pub async fn wait(&self, ids: &[String]) -> Result<(), String> {
        let jobs: Vec<_> = {
            let all = self.jobs.lock().unwrap();
            ids.iter()
                .map(|id| all.get(id).cloned().ok_or("传输任务不存在"))
                .collect::<Result<_, _>>()?
        };
        loop {
            let mut complete = true;
            for job in &jobs {
                let rt = job.runtime.lock().unwrap();
                match rt.state["status"].as_str().unwrap_or("") {
                    "completed" => {}
                    "cancelled" => return Err("传输已取消".into()),
                    "paused" if rt.state["error"].is_string() => {
                        return Err(rt.state["error"].as_str().unwrap().into());
                    }
                    "failed" => return Err(rt.state["error"].as_str().unwrap_or("传输失败").into()),
                    _ => complete = false,
                }
            }
            if complete {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    pub async fn enqueue(
        self: &Arc<Self>,
        service: &Arc<Service>,
        args: &Value,
    ) -> Result<Value, String> {
        if self.closing.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        let mut sources: Vec<Location> =
            serde_json::from_value(args["sources"].clone()).map_err(|_| "传输来源无效")?;
        let mut target: Location =
            serde_json::from_value(args["target"].clone()).map_err(|_| "传输目标无效")?;
        let available = MAX_JOBS.saturating_sub(self.jobs.lock().unwrap().len());
        let width = if sources.windows(2).all(|pair| pair[0].profile_id == pair[1].profile_id) {
            roots_per_job(sources.len(), available)?
        } else if sources.len() <= available {
            // One worker must never cross source profile boundaries.
            1
        } else {
            return Err("传输记录已满，请清除已完成任务".into());
        };
        Location::bind(service, std::iter::once(&mut target).chain(&mut sources))?;
        let disk = Disk::connect(service, &target).await?;
        target.path = disk.canonical(&target.path).await?;
        if disk.stat(&target.path).await?.is_none_or(|s| s.kind != 1) {
            return Err("目标必须是文件夹".into());
        }
        let batch = uuid::Uuid::new_v4().to_string();
        let mut roots = Vec::with_capacity(sources.len());
        let mut canonical_parents = HashMap::new();
        let single_name = if sources.len() == 1 {
            args["name"].as_str().map(str::to_owned)
        } else {
            None
        };
        for source in sources {
            if source.profile_id.is_none() && target.profile_id.is_none() {
                return Err("不支持本地文件间复制".into());
            }
            files::valid_path(&source.path)?;
            // Canonicalize only parents so links remain copyable. Most large
            // selections share one parent and need just one SFTP realpath.
            let label = source.name()?;
            let parent = source.parent();
            let key = (parent.profile_id.clone(), parent.path.clone());
            if !canonical_parents.contains_key(&key) {
                let disk = Disk::connect(service, &source).await?;
                let path = disk.canonical(&parent.path).await?;
                canonical_parents.insert(key.clone(), Location { path, ..parent });
            }
            let parent = &canonical_parents[&key];
            let source = parent.child(&label)?;
            let destination = target.child(single_name.as_deref().unwrap_or(&label))?;
            // All source LSTATs run in prepare under the worker semaphore.
            if source.profile_id == destination.profile_id
                && destination
                    .path
                    .starts_with(&format!("{}/", source.path.trim_end_matches('/')))
            {
                return Err("不能将文件夹复制到自身或其子目录".into());
            }
            roots.push((source, destination));
        }
        let mut pending = Vec::new();
        for chunk in roots.chunks(width) {
            let (source, destination) = chunk[0].clone();
            let label = source.name()?;
            let plan = Plan {
                extra_roots: chunk[1..].to_vec(),
                ..Default::default()
            };
            let id = uuid::Uuid::new_v4().to_string();
            let direction = if source.profile_id.is_none() {
                "upload"
            } else if destination.profile_id.is_none() {
                "download"
            } else {
                "copy"
            };
            let mut state = json!({"id":id,"name":label,"source":source.public(),"target":destination.public(),"direction":direction,"status":"queued","total":null,"transferred":0,"skipped":0,"nativeDrop":args["nativeDrop"] == true,"speed":0,"elapsed":0,"remaining":null,"error":null,"createdAt":crate::service::now(),"currentPath":source.path});
            if chunk.len() > 1 {
                state["sourceCount"] = json!(chunk.len());
            }
            pending.push(Arc::new(Job {
                id,
                source,
                target: destination,
                batch: batch.clone(),
                runtime: Mutex::new(JobRuntime {
                    state,
                    elapsed: Elapsed::default(),
                    decision: None,
                }),
                desired: AtomicU8::new(0),
                running: AtomicBool::new(false),
                streaming: AtomicBool::new(false),
                wake: Notify::new(),
                plan: AsyncMutex::new(plan.clone()),
                snapshot: Mutex::new(plan),
            }));
        }
        {
            let mut jobs = self.jobs.lock().unwrap();
            if self.closing.load(Ordering::SeqCst) {
                return Err("应用正在关闭".into());
            }
            if jobs.len() + pending.len() > MAX_JOBS {
                return Err("传输记录已满，请清除已完成任务".into());
            }
            for job in &pending {
                jobs.insert(job.id.clone(), job.clone());
            }
        }
        self.cleanup_local();
        let ids: Vec<_> = pending.iter().map(|j| j.id.clone()).collect();
        self.request_persist();
        for job in &pending {
            let initial_state = job.runtime.lock().unwrap().state.clone();
            service.file_event(initial_state);
        }
        for job in pending {
            self.start(service, job);
        }
        Ok(json!(ids))
    }
    pub fn control(
        self: &Arc<Self>,
        service: &Arc<Service>,
        args: &Value,
    ) -> Result<Value, String> {
        let id = field(args, "id")?;
        let action = field(args, "action")?;
        if self.closing.load(Ordering::SeqCst)
            && matches!(action, "resume" | "retry" | "cancel")
        {
            return Err("应用正在关闭".into());
        }
        let job = self
            .jobs
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or("传输任务不存在")?;
        let status = {
            let rt = job.runtime.lock().unwrap();
            if rt.state["requiresNewDrag"] == true && matches!(action, "pause" | "resume" | "retry") {
                return Err(EXPIRED_DRAG.into());
            }
            rt.state["status"].as_str().unwrap_or("").to_owned()
        };
        if ["completed", "cancelled"].contains(&status.as_str()) && action != "dismiss" {
            return Err("传输任务已经结束".into());
        }
        match action {
            "pause" => {
                job.desired.store(1, Ordering::SeqCst);
                if !job.streaming.load(Ordering::SeqCst) {
                    job.update(service, "paused", None);
                    self.request_persist();
                }
            }
            "resume" | "retry" => {
                if let Err(reason) = connections_ready(service, [&job.source, &job.target]) {
                    self.pause_for_target(service, &job, reason);
                    return Ok(Value::Null);
                }
                {
                    // A sibling can invalidate the drag during the connection check.
                    let mut rt = job.runtime.lock().unwrap();
                    if rt.state["requiresNewDrag"] == true {
                        return Err(EXPIRED_DRAG.into());
                    }
                    job.desired.store(0, Ordering::SeqCst);
                    job.update_locked(service, &mut rt, "queued", None);
                }
                self.request_persist();
                self.start(service, job.clone());
            }
            "cancel" => {
                job.desired.store(2, Ordering::SeqCst);
                self.start(service, job.clone());
            }
            "resolve" => {
                let decision = field(args, "decision")?;
                if !["overwrite", "skip", "keep"].contains(&decision) {
                    return Err("同名文件选项无效".into());
                }
                // A group can encounter the same destination more than once.
                // Check and consume the prompt while holding both decision locks.
                let mut rt = job.runtime.lock().unwrap();
                let mut batch = self.decisions.lock().unwrap();
                if rt.state["status"] != "conflict"
                    || job.desired.load(Ordering::SeqCst) != 0
                    || !args["conflictId"].is_string()
                    || args["conflictId"] != rt.state["conflictId"]
                    || rt.decision.is_some()
                    || batch.contains_key(&job.batch)
                {
                    return Err("同名文件已变化，请重新确认".into());
                }
                if args["all"] == true {
                    batch.insert(job.batch.clone(), decision.into());
                }
                rt.decision = Some(decision.into());
            }
            "dismiss" => {
                if !["completed", "cancelled"].contains(&status.as_str())
                    || job.running.load(Ordering::SeqCst)
                {
                    return Err("请先取消任务再清除记录".into());
                }
                let profile_ids: Vec<String> = [job.source.profile_id.clone(), job.target.profile_id.clone()]
                    .into_iter()
                    .flatten()
                    .collect();
                self.jobs.lock().unwrap().remove(id);
                self.request_persist();
                service.file_event(json!({"removed":id,"profileIds":profile_ids}));
                return Ok(Value::Null);
            }
            _ => return Err("不支持的传输操作".into()),
        }
        job.wake.notify_one();
        Ok(Value::Null)
    }
    fn start(self: &Arc<Self>, service: &Arc<Service>, job: Arc<Job>) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        if job.running.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.closing.load(Ordering::SeqCst) {
            job.running.store(false, Ordering::SeqCst);
            return;
        }
        let seq = self.next_worker_seq.fetch_add(1, Ordering::SeqCst);
        let owner = self.clone();
        let service = Arc::downgrade(service);
        let job_id = job.id.clone();
        let mut workers = self.workers.lock().unwrap();
        if self.closing.load(Ordering::SeqCst) {
            job.running.store(false, Ordering::SeqCst);
            return;
        }
        let handle = tokio::spawn(async move {
            let mut recheck_cancel = false;
            if let Some(service) = service.upgrade() {
                let mut plan = job.plan.lock().await;
                let outcome = owner.drive(&service, &job, &mut plan).await;
                let desired = job.desired.load(Ordering::SeqCst);
                if desired == 2 {
                    let mut cleanup_profiles = Vec::new();
                    let mut cleanup_local = false;
                    for step in &plan.steps {
                        if let Some(part) = &step.part {
                            let removed = match Disk::connect(&service, part).await {
                                Ok(disk) => disk.remove_or_missing(&part.path).await.is_ok(),
                                Err(_) => false,
                            };
                            if !removed {
                                if let Some(pid) = &part.profile_id {
                                    if !cleanup_profiles.contains(pid) {
                                        cleanup_profiles.push(pid.clone());
                                    }
                                } else {
                                    cleanup_local = true;
                                }
                                owner.queue_cleanup(part.clone());
                            }
                        }
                    }
                    drop(plan);
                    job.running.store(false, Ordering::SeqCst);
                    job.update(&service, "cancelled", None);
                    let _ = owner.persist_blocking().await;
                    for pid in cleanup_profiles {
                        owner.cleanup_profile(&service, &pid);
                    }
                    if cleanup_local {
                        owner.cleanup_local();
                    }
                } else if desired == 3 || outcome.as_ref().is_err_and(|error| error == SHUTDOWN) {
                    job.sync_prepared_plan(&plan);
                    let transferred = plan.completed + plan.steps.get(plan.index).map_or(0, |s| s.offset);
                    drop(plan);
                    job.desired.store(1, Ordering::SeqCst);
                    job.running.store(false, Ordering::SeqCst);
                    job.set_transferred_and_pause(&service, transferred);
                    let _ = owner.persist_blocking().await;
                } else {
                    match outcome {
                        Ok(()) => {
                            drop(plan);
                            job.running.store(false, Ordering::SeqCst);
                            job.update(&service, "completed", None);
                            let _ = owner.persist_blocking().await;
                        }
                        Err(error) => {
                            job.sync_prepared_plan(&plan);
                            drop(plan);
                            job.running.store(false, Ordering::SeqCst);
                            if job.desired.load(Ordering::SeqCst) == 2
                                && !owner.closing.load(Ordering::SeqCst)
                            {
                                recheck_cancel = true;
                            } else {
                                job.update(&service, "failed", Some(error));
                                let _ = owner.persist_blocking().await;
                            }
                        }
                    }
                }
            } else {
                job.running.store(false, Ordering::SeqCst);
            }
            {
                let mut workers = owner.workers.lock().unwrap();
                if workers.get(&job.id).is_some_and(|(s, _)| *s == seq) {
                    workers.remove(&job.id);
                }
            }
            if recheck_cancel
                || (job.desired.load(Ordering::SeqCst) == 2 && !owner.closing.load(Ordering::SeqCst))
            {
                if let Some(service) = service.upgrade() {
                    let status = job.runtime.lock().unwrap().state["status"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    if !matches!(status.as_str(), "completed" | "cancelled") {
                        owner.start(&service, job);
                    }
                }
            }
        });
        workers.insert(job_id, (seq, handle));
    }
    async fn drive(
        self: &Arc<Self>,
        service: &Arc<Service>,
        job: &Job,
        plan: &mut Plan,
    ) -> Result<(), String> {
        job.ready().await?;
        if !plan.prepared {
            loop {
                match self.prepare(service, job, plan).await {
                    Ok(()) => {
                        job.sync_prepared_plan(plan);
                        self.request_persist();
                        break;
                    }
                    Err(error) if error == SHUTDOWN => return Err(SHUTDOWN.into()),
                    Err(error) if error == REOPEN => {
                        if job.desired.load(Ordering::SeqCst) == 1 {
                            job.update(service, "paused", None);
                            self.request_persist();
                        }
                        job.ready().await?;
                    }
                    Err(error) => {
                        if job.desired.load(Ordering::SeqCst) == 1 {
                            job.update(service, "paused", None);
                            self.request_persist();
                            job.ready().await?;
                            continue;
                        }
                        self.reconnect(service, job, [&job.source, &job.target], error)
                            .await?
                    }
                }
            }
        }
        let mut last_step_persist = Instant::now();
        while plan.index < plan.steps.len() {
            job.ready().await?;
            let step_index = plan.index;
            let old_target = plan.steps[step_index].target.path.clone();
            let result = self.copy_step(service, job, step_index, plan).await;
            match result {
                Ok(()) => {
                    let step = &plan.steps[step_index];
                    let directory = step.stamp.kind == 1;
                    let skipped = step.skipped;
                    let new_target = step.target.path.clone();
                    let completed_file_size = if step.stamp.kind == 0 && !skipped {
                        step.stamp.size
                    } else {
                        0
                    };
                    if step.stamp.kind == 0 {
                        if skipped {
                            plan.skipped += step.stamp.size;
                        } else {
                            plan.completed += step.stamp.size;
                        }
                    }
                    plan.index += 1;
                    let mut renamed_prefix: Option<(String, String)> = None;
                    if directory && (skipped || old_target != new_target) {
                        let separator = if job.target.profile_id.is_some() {
                            '/'
                        } else {
                            std::path::MAIN_SEPARATOR
                        };
                        let prefix = format!("{old_target}{separator}");
                        if skipped {
                            while plan.index < plan.steps.len()
                                && plan.steps[plan.index].target.path.starts_with(&prefix)
                            {
                                if plan.steps[plan.index].stamp.kind == 0 {
                                    plan.skipped += plan.steps[plan.index].stamp.size;
                                }
                                plan.index += 1;
                            }
                        } else {
                            for next in &mut plan.steps[plan.index..] {
                                if next.target.path.starts_with(&prefix) {
                                    next.target.path = format!(
                                        "{new_target}{}",
                                        &next.target.path[old_target.len()..]
                                    );
                                } else {
                                    break;
                                }
                            }
                            renamed_prefix = Some((prefix, new_target));
                        }
                    }
                    job.set_skipped(plan.skipped);
                    job.progress(service, plan.completed, 0.);
                    job.advance_plan_snapshot(
                        step_index,
                        plan.index,
                        plan.completed,
                        plan.skipped,
                        renamed_prefix
                            .as_ref()
                            .map(|(p, r)| (p.as_str(), r.as_str())),
                    );
                    if completed_file_size >= PERSIST_BYTES
                        || last_step_persist.elapsed() >= PERSIST_INTERVAL
                    {
                        self.request_persist();
                        last_step_persist = Instant::now();
                    }
                }
                Err(error) => {
                    if job.desired.load(Ordering::SeqCst) == 2 {
                        return Err(error);
                    }
                    if error == SHUTDOWN || job.desired.load(Ordering::SeqCst) == 3 {
                        return Err(SHUTDOWN.into());
                    }
                    if error == REOPEN {
                        if job.desired.load(Ordering::SeqCst) == 1 {
                            job.update(service, "paused", None);
                            self.request_persist();
                        }
                        job.ready().await?;
                        continue;
                    }
                    if job.desired.load(Ordering::SeqCst) == 1 {
                        job.update(service, "paused", None);
                        self.request_persist();
                        job.ready().await?;
                        continue;
                    }
                    let step = &plan.steps[step_index];
                    self.reconnect(service, job, [&step.source, &step.target], error)
                        .await?;
                }
            }
        }
        Ok(())
    }
    fn pause_for_target(self: &Arc<Self>, service: &Service, job: &Job, reason: &str) {
        let native_drop = job.runtime.lock().unwrap().state["nativeDrop"] == true;
        if reason == CHANGED_TARGET && native_drop {
            // The OS requests all files in one drag through a single temporary
            // directory. Returning an error ends that promise for every item.
            // Snapshot the batch first, then lock only one runtime at a time.
            let batch: Vec<_> = self.jobs.lock().unwrap().values()
                .filter(|other| other.batch == job.batch)
                .cloned()
                .collect();
            for other in batch {
                let mut rt = other.runtime.lock().unwrap();
                if rt.state["nativeDrop"] != true || rt.state["requiresNewDrag"] == true
                    || matches!(rt.state["status"].as_str(), Some("completed" | "cancelled"))
                {
                    continue;
                }
                if other.desired.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_ok()
                    || other.desired.load(Ordering::SeqCst) == 1
                {
                    other.update_locked(service, &mut rt, "paused", Some(EXPIRED_DRAG.into()));
                    other.wake.notify_one();
                }
            }
            self.request_persist();
            return;
        }
        // Do not override cancellation or shutdown.
        if job.desired.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            || job.desired.load(Ordering::SeqCst) == 1
        {
            job.update(service, "paused", Some(reason.into()));
            self.request_persist();
        }
    }
    async fn reconnect(
        self: &Arc<Self>,
        service: &Service,
        job: &Job,
        locations: [&Location; 2],
        error: String,
    ) -> Result<(), String> {
        let desired = job.desired.load(Ordering::SeqCst);
        if desired == 2 {
            return Err(error);
        }
        if desired == 3 {
            return Err(SHUTDOWN.into());
        }
        match connections_ready(service, locations) {
            Err(reason) => self.pause_for_target(service, job, reason),
            Ok(ready) => {
                for location in locations {
                    if let Some(id) = &location.profile_id {
                        service.files.invalidate(id);
                    }
                }
                if ready {
                    return Err(error);
                }
                job.update(service, "waiting", Some(error));
                self.request_persist();
            }
        }
        loop {
            job.ready().await?;
            match connections_ready(service, locations) {
                Err(reason) => self.pause_for_target(service, job, reason),
                Ok(true) => return Ok(()),
                Ok(false) => {
                    tokio::select! { _ = tokio::time::sleep(Duration::from_secs(1)) => {}, _ = job.wake.notified() => {} }
                }
            }
        }
    }
    async fn prepare(&self, service: &Arc<Service>, job: &Job, plan: &mut Plan) -> Result<(), String> {
        let _slot = self.slot(job).await?;
        job.update(service, "scanning", None);
        connections_ready(service, [&job.source, &job.target])?;
        let source = Disk::connect(service, &job.source).await?;
        let mut stack: Vec<_> = plan.extra_roots.iter().rev().cloned().collect();
        stack.push((job.source.clone(), job.target.clone()));
        let mut steps = Vec::new();
        let mut total = 0u64;
        while let Some((from, to)) = stack.pop() {
            job.check_active()?;
            if !plan.extra_roots.is_empty() {
                job.set_batch_paths(&from, &to);
            }
            // LSTAT owns no handle. Drop it on pause/cancel, but keep the
            // same request across stale wakeups. Directory reads still close
            // their handles before returning.
            let stamp = {
                let lookup = source.stat(&from.path);
                tokio::pin!(lookup);
                loop {
                    let notified = job.wake.notified();
                    job.check_active()?;
                    tokio::select! {
                        _ = notified => continue,
                        result = &mut lookup => {
                            job.check_active()?;
                            break result?.ok_or("来源已不存在")?;
                        }
                    }
                }
            };
            if stamp.kind == 3 {
                return Err(format!("不能传输特殊文件：{}", from.path));
            }
            if stamp.kind == 1 {
                for name in source.list(&from.path).await?.into_iter().rev() {
                    stack.push((from.child(&name)?, to.child(&name)?));
                }
            } else if stamp.kind == 0 {
                total = total.checked_add(stamp.size).ok_or("传输大小溢出")?;
            }
            steps.push(Step {
                source: from,
                target: to,
                stamp,
                offset: 0,
                part: None,
                approved: false,
                baseline: None,
                skipped: false,
                finalizing: false,
            });
            if steps.len() + stack.len() > 1_000_000 {
                return Err("目录项目过多，请分批传输".into());
            }
        }
        plan.extra_roots.clear();
        plan.steps = steps;
        plan.prepared = true;
        job.runtime.lock().unwrap().state["total"] = json!(total);

        Ok(())
    }
    async fn slot(&self, job: &Job) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        loop {
            job.ready().await?;
            tokio::select! {
                permit = self.slots.clone().acquire_owned() => {
                    let permit = permit.map_err(|_| "传输队列已关闭")?;
                    if job.desired.load(Ordering::SeqCst) == 0 { return Ok(permit); }
                }
                _ = job.wake.notified() => {}
            }
        }
    }
    async fn check_step_paths(source: &Disk, target: &Disk, step: &Step) -> Result<(), String> {
        if source.stat(&step.source.path).await?.as_ref() != Some(&step.stamp) {
            return Err("来源文件已变化，无法安全续传；请取消任务并重新传输".into());
        }
        let parent = step.target.parent();
        if target.stat(&parent.path).await?.is_none_or(|s| s.kind != 1) {
            return Err("目标父目录不存在或被符号链接替换".into());
        }
        if target.canonical(&parent.path).await? != parent.path {
            return Err("目标父目录已被符号链接替换".into());
        }
        Ok(())
    }
    async fn copy_step(
        self: &Arc<Self>,
        service: &Arc<Service>,
        job: &Job,
        step_index: usize,
        plan: &mut Plan,
    ) -> Result<(), String> {
        let mut _slot = self.slot(job).await?;
        let completed = plan.completed;
        let skipped = plan.skipped;
        let remaining_steps = plan.steps.len().saturating_sub(step_index);
        let mut renamed_dir: Option<(String, String)> = None;
        let step = &mut plan.steps[step_index];
        job.set_batch_paths(&step.source, &step.target);
        let source = Disk::connect(service, &step.source).await?;
        let target = Disk::connect(service, &step.target).await?;
        Self::check_step_paths(&source, &target, step).await?;
        if !step.approved {
            let existing = target.stat(&step.target.path).await?;
            if let Some(existing) = existing.as_ref() {
                // Waiting for a human must not occupy one of the global transfer slots.
                drop(_slot);
                let decision = self.conflict(service, job, step).await?;
                job.update(service, "running", None);
                if decision == "skip" {
                    step.skipped = true;
                    return Ok(());
                }
                _slot = self.slot(job).await?;
                Self::check_step_paths(&source, &target, step).await?;
                if decision == "keep" {
                    let original = step.target.clone();
                    for index in 1..10000 {
                        let label = original.name()?;
                        let (stem, extension) = if step.stamp.kind == 1 {
                            (label.as_str(), "")
                        } else {
                            label
                                .rsplit_once('.')
                                .filter(|(s, _)| !s.is_empty())
                                .map(|(s, e)| (s, e))
                                .unwrap_or((&label, ""))
                        };
                        let name = format!(
                            "{stem} ({index}){}",
                            if extension.is_empty() {
                                String::new()
                            } else {
                                format!(".{extension}")
                            }
                        );
                        let candidate = original.parent().child(&name)?;
                        if target.stat(&candidate.path).await?.is_none() {
                            if step.stamp.kind == 1 {
                                renamed_dir = Some((original.path.clone(), candidate.path.clone()));
                            }
                            step.target = candidate;
                            job.set_batch_paths(&step.source, &step.target);
                            if step.source.profile_id == job.source.profile_id
                                && step.source.path == job.source.path
                            {
                                job.runtime.lock().unwrap().state["target"] = step.target.public();
                            }
                            break;
                        }
                        if index == 9999 {
                            return Err("无法找到可用的文件名".into());
                        }
                    }
                } else {
                    if target.stat(&step.target.path).await?.as_ref() != Some(existing) {
                        return Err("目标文件已变化，请重新确认".into());
                    }
                    if (existing.kind == 1) != (step.stamp.kind == 1) {
                        return Err("不能用文件覆盖文件夹，请选择保留两份".into());
                    }
                    if step.source.profile_id == step.target.profile_id
                        && step.source.path == step.target.path
                    {
                        return Err("不能覆盖来源文件本身，请选择保留两份".into());
                    }
                    step.baseline = Some(existing.clone());
                }
            }
            step.approved = true;
        }
        if let Some((old_target, new_target)) = renamed_dir {
            let separator = if job.target.profile_id.is_some() {
                '/'
            } else {
                std::path::MAIN_SEPARATOR
            };
            let prefix = format!("{old_target}{separator}");
            for next in &mut plan.steps[step_index + 1..] {
                if next.target.path.starts_with(&prefix) {
                    next.target.path = format!("{new_target}{}", &next.target.path[old_target.len()..]);
                } else {
                    break;
                }
            }
            job.sync_prepared_plan(plan);
            self.request_persist();
        }
        let step = &mut plan.steps[step_index];
        if step.stamp.kind == 1 {
            return target.mkdir(&step.target.path).await;
        }
        if step.stamp.kind == 2 {
            let link = source.link_target(&step.source.path).await?;
            if step.finalizing {
                if let Some(part) = step.part.clone() {
                    let part_gone = target.stat(&part.path).await?.is_none();
                    let new_link_published =
                        !cfg!(windows) && matches!(target, Disk::Local) && step.baseline.is_none();
                    if (part_gone || new_link_published)
                        && target
                            .stat(&step.target.path)
                            .await?
                            .is_some_and(|m| m.kind == 2)
                        && target.link_target(&step.target.path).await.ok().as_deref()
                            == Some(link.as_str())
                    {
                        if !part_gone {
                            target.remove_or_missing(&part.path).await?;
                        }
                        step.part = None;
                        step.finalizing = false;
                        return Ok(());
                    }
                    target.remove_or_missing(&part.path).await?;
                    step.part = None;
                    step.finalizing = false;
                }
            }
            let part = step
                .target
                .parent()
                .child(&format!(".lion-{}.part", uuid::Uuid::new_v4()))?;
            let directory = if let Ok(resolved) = source.canonical(&step.source.path).await {
                source.stat(&resolved).await?.is_some_and(|m| m.kind == 1)
            } else {
                false
            };
            target.symlink(&link, &part.path, directory).await?;
            step.part = Some(part.clone());
            loop {
                job.ready().await?;
                if self.closing.load(Ordering::SeqCst) {
                    return Err(SHUTDOWN.into());
                }
                step.finalizing = true;
                job.sync_step(step_index, step, completed, skipped);
                if remaining_steps <= 64 {
                    self.persist_blocking().await?;
                } else {
                    self.request_persist();
                }
                if job.desired.load(Ordering::SeqCst) == 0 && !self.closing.load(Ordering::SeqCst) {
                    if target.stat(&step.target.path).await? != step.baseline {
                        return Err("目标文件在传输期间变化，目标文件未替换".into());
                    }
                    if self.closing.load(Ordering::SeqCst) {
                        return Err(SHUTDOWN.into());
                    }
                    job.check_active()?;
                    break;
                }
            }
            target
                .rename(&part.path, &step.target.path, step.baseline.is_some())
                .await?;
            step.part = None;
            step.finalizing = false;
            return Ok(());
        }

        job.runtime.lock().unwrap().state["currentPath"] = json!(step.source.path);
        job.update(service, "running", None);

        if let Some(part) = step.part.clone() {
            #[cfg(unix)]
            if matches!(target, Disk::Local) {
                use std::os::unix::fs::MetadataExt;
                if let (Ok(part_meta), Ok(dest_meta)) = (
                    fs::symlink_metadata(&part.path).await,
                    fs::symlink_metadata(&step.target.path).await,
                ) {
                    if part_meta.dev() == dest_meta.dev() && part_meta.ino() == dest_meta.ino() {
                        target.remove_or_missing(&part.path).await?;
                        step.part = None;
                        step.finalizing = false;
                        step.offset = step.stamp.size;
                        return Ok(());
                    }
                }
            }
            match target.stat(&part.path).await? {
                Some(partial) => {
                    if partial.kind != 0 || partial.size > step.stamp.size {
                        return Err("续传临时文件已变化".into());
                    }
                    if partial.size < step.offset {
                        step.offset = partial.size;
                        job.sync_step(step_index, step, completed, skipped);
                        job.progress(service, completed + step.offset, 0.);
                    } else if partial.size > step.offset {
                        // Truncate any unacknowledged suffix left after a crash so resume starts cleanly.
                        target.truncate_existing(&part.path, step.offset).await?;
                    }
                    let mut src_reader = RangeReader::open(&source, &step.source.path).await?;
                    let mut dst_reader = RangeReader::open(&target, &part.path).await?;
                    let verify =
                        verify_resume_prefix(&mut src_reader, &mut dst_reader, step.offset, job)
                            .await;
                    src_reader.close().await;
                    dst_reader.close().await;
                    verify?;
                }
                None => {
                    if step.finalizing {
                        if let Some(dest) = target.stat(&step.target.path).await? {
                            if dest.kind == 0 && dest.size == step.stamp.size {
                                let mut src_reader =
                                    RangeReader::open(&source, &step.source.path).await?;
                                let mut dst_reader =
                                    RangeReader::open(&target, &step.target.path).await?;
                                let verify = verify_resume_prefix(
                                    &mut src_reader,
                                    &mut dst_reader,
                                    step.stamp.size,
                                    job,
                                )
                                .await;
                                src_reader.close().await;
                                dst_reader.close().await;
                                if verify.is_ok() {
                                    step.part = None;
                                    step.finalizing = false;
                                    step.offset = step.stamp.size;
                                    return Ok(());
                                }
                            }
                        }
                    }
                    return Err("续传临时文件已不存在".into());
                }
            }
        } else {
            let part = step
                .target
                .parent()
                .child(&format!(".lion-{}.part", uuid::Uuid::new_v4()))?;
            create_empty_part(&target, &part.path).await?;
            step.part = Some(part);
            job.sync_step(step_index, step, completed, skipped);
            self.request_persist();
        }

        let part_path = step.part.as_ref().unwrap().path.clone();
        match &target {
            Disk::Remote(dst_sftp) => {
                self.stream_to_remote(
                    service,
                    job,
                    step_index,
                    step,
                    completed,
                    skipped,
                    &source,
                    dst_sftp,
                    &part_path,
                )
                .await?;
            }
            Disk::Local => {
                let Disk::Remote(src_sftp) = &source else {
                    return Err("不支持本地文件间复制".into());
                };
                self.stream_to_local(
                    service,
                    job,
                    step_index,
                    step,
                    completed,
                    skipped,
                    src_sftp,
                    &part_path,
                )
                .await?;
            }
        }

        match job.desired.load(Ordering::SeqCst) {
            1 => {
                job.sync_step(step_index, step, completed, skipped);
                self.request_persist();
                return Err(REOPEN.into());
            }
            3 => {
                job.sync_step(step_index, step, completed, skipped);
                self.request_persist();
                return Err(SHUTDOWN.into());
            }
            _ => {}
        }
        loop {
            job.ready().await?;
            if self.closing.load(Ordering::SeqCst) {
                return Err(SHUTDOWN.into());
            }
            step.finalizing = true;
            job.sync_step(step_index, step, completed, skipped);
            if remaining_steps <= 64 {
                self.persist_blocking().await?;
            } else {
                self.request_persist();
            }
            if job.desired.load(Ordering::SeqCst) == 0 && !self.closing.load(Ordering::SeqCst) {
                if source.stat(&step.source.path).await?.as_ref() != Some(&step.stamp) {
                    return Err("来源文件在传输期间变化，目标文件未替换".into());
                }
                if target.stat(&step.target.path).await? != step.baseline {
                    return Err("目标文件在传输期间变化，目标文件未替换".into());
                }
                match target.stat(&part_path).await? {
                    Some(meta) if meta.kind == 0 && meta.size == step.stamp.size => {}
                    _ => return Err("续传临时文件长度不完整".into()),
                }
                if self.closing.load(Ordering::SeqCst) {
                    return Err(SHUTDOWN.into());
                }
                job.check_active()?;
                break;
            }
        }
        target
            .rename(&part_path, &step.target.path, step.baseline.is_some())
            .await?;
        step.part = None;
        step.finalizing = false;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_to_remote(
        self: &Arc<Self>,
        service: &Arc<Service>,
        job: &Job,
        step_index: usize,
        step: &mut Step,
        completed: u64,
        skipped: u64,
        source: &Disk,
        dst_sftp: &Arc<TransferSftp>,
        part_path: &str,
    ) -> Result<(), String> {
        let _streaming = StreamingGuard::new(&job.streaming);
        let mut local_src = match source {
            Disk::Local => {
                let mut f = fs::File::open(&step.source.path)
                    .await
                    .map_err(|e| e.to_string())?;
                f.seek(SeekFrom::Start(step.offset))
                    .await
                    .map_err(|e| e.to_string())?;
                Some(f)
            }
            Disk::Remote(_) => None,
        };
        let remote_src = match source {
            Disk::Remote(src_sftp) => {
                let handle = src_sftp
                    .raw
                    .open(&step.source.path, OpenFlags::READ, FileAttributes::empty())
                    .await
                    .map_err(|e| e.to_string())?
                    .handle;
                Some((src_sftp.clone(), handle))
            }
            Disk::Local => None,
        };
        let write_handle = match dst_sftp
            .raw
            .open(part_path, OpenFlags::WRITE, FileAttributes::empty())
            .await
        {
            Ok(opened) => opened.handle,
            Err(err) => {
                if let Some((src_sftp, src_handle)) = remote_src {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), src_sftp.raw.close(src_handle))
                            .await;
                }
                return Err(err.to_string());
            }
        };

        let chunk_len = dst_sftp.write_len.min(CHUNK).max(1);
        let mut submitted = step.offset;
        let mut acked = step.offset;
        let mut in_flight: VecDeque<(u64, u64, JoinHandle<Result<(), String>>)> = VecDeque::new();
        let mut report = Instant::now();
        let mut report_bytes = acked;
        let mut last_persist = Instant::now();
        let mut last_persisted_offset = acked;
        let mut interrupt: Option<&'static str> = None;
        let mut stream_error: Option<String> = None;

        loop {
            if stream_error.is_none() && interrupt.is_none() {
                match job.desired.load(Ordering::SeqCst) {
                    1 => interrupt = Some(REOPEN),
                    3 => interrupt = Some(SHUTDOWN),
                    2 => stream_error = Some("传输已取消".into()),
                    _ => {}
                }
            }

            if stream_error.is_none()
                && interrupt.is_none()
                && submitted < step.stamp.size
                && in_flight.len() < MAX_IN_FLIGHT
            {
                let to_read = (step.stamp.size - submitted).min(chunk_len as u64) as usize;
                let data_result: Result<Vec<u8>, String> = if let Some(file) = local_src.as_mut() {
                    let mut buf = vec![0u8; to_read];
                    let mut filled = 0usize;
                    while filled < to_read {
                        match file.read(&mut buf[filled..]).await {
                            Ok(0) => break,
                            Ok(n) => filled += n,
                            Err(e) => {
                                drop(buf);
                                return_err_close_remote(
                                    dst_sftp,
                                    write_handle,
                                    remote_src,
                                    &mut in_flight,
                                    acked,
                                    step,
                                    job,
                                    step_index,
                                    completed,
                                    skipped,
                                    service,
                                )
                                .await;
                                return Err(e.to_string());
                            }
                        }
                    }
                    if filled == 0 {
                        Err("来源文件在传输期间缩短".into())
                    } else {
                        buf.truncate(filled);
                        Ok(buf)
                    }
                } else if let Some((src_sftp, src_handle)) = remote_src.as_ref() {
                    let req = (to_read as u32).min(src_sftp.read_len.max(1) as u32);
                    match src_sftp.raw.read(src_handle.as_bytes(), submitted, req).await {
                        Ok(d) if !d.data.is_empty() => Ok(d.data),
                        Ok(_) => Err("来源文件在传输期间缩短".into()),
                        Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                            Err("来源文件在传输期间缩短".into())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                } else {
                    unreachable!()
                };

                match data_result {
                    Ok(chunk) => {
                        let start = submitted;
                        let end = submitted + chunk.len() as u64;
                        let raw = dst_sftp.raw.clone();
                        let handle = write_handle.clone();
                        let task = tokio::spawn(async move {
                            raw.write(handle, start, chunk)
                                .await
                                .map(|_| ())
                                .map_err(|e| e.to_string())
                        });
                        in_flight.push_back((start, end, task));
                        submitted = end;
                        continue;
                    }
                    Err(err) => {
                        stream_error = Some(err);
                    }
                }
            }

            if let Some((_, end, task)) = in_flight.pop_front() {
                let res = if interrupt == Some(SHUTDOWN) {
                    match tokio::time::timeout(Duration::from_secs(2), task).await {
                        Ok(joined) => joined.map_err(|e| e.to_string()).and_then(|r| r),
                        Err(_) => {
                            stream_error.get_or_insert_with(|| "关闭超时".into());
                            break;
                        }
                    }
                } else {
                    task.await.map_err(|e| e.to_string()).and_then(|r| r)
                };
                match res {
                    Ok(()) if stream_error.is_none() => {
                        acked = end;
                        step.offset = acked;
                        if report.elapsed() >= Duration::from_millis(150) || acked == step.stamp.size
                        {
                            job.progress(
                                service,
                                completed + acked,
                                (acked - report_bytes) as f64
                                    / report.elapsed().as_secs_f64().max(0.001),
                            );
                            report = Instant::now();
                            report_bytes = acked;
                        }
                        if last_persist.elapsed() >= PERSIST_INTERVAL
                            || acked.saturating_sub(last_persisted_offset) >= PERSIST_BYTES
                        {
                            job.sync_step(step_index, step, completed, skipped);
                            self.request_persist();
                            last_persist = Instant::now();
                            last_persisted_offset = acked;
                        }
                    }
                    Ok(()) => {}
                    Err(err) => {
                        stream_error.get_or_insert(err);
                    }
                }
            } else {
                break;
            }
        }

        if let Some((src_sftp, src_handle)) = remote_src {
            let _ = tokio::time::timeout(Duration::from_secs(2), src_sftp.raw.close(src_handle))
                .await;
        }

        if stream_error.is_some() {
            // Truncate back to the highest contiguous ACKed offset so no sparse hole can remain.
            let trunc_res = tokio::time::timeout(
                Duration::from_secs(2),
                dst_sftp.raw.fsetstat(
                    &write_handle,
                    FileAttributes {
                        size: Some(acked),
                        ..FileAttributes::empty()
                    },
                ),
            )
            .await;
            let _ = tokio::time::timeout(Duration::from_secs(2), dst_sftp.raw.close(write_handle))
                .await;
            step.offset = acked;
            job.sync_step(step_index, step, completed, skipped);
            job.progress(service, completed + acked, 0.);
            let err = stream_error.unwrap();
            if interrupt != Some(SHUTDOWN) {
                match trunc_res {
                    Err(_) => return Err(format!("{err}（截断超时）")),
                    Ok(Err(e)) => return Err(format!("{err}（截断失败：{e}）")),
                    Ok(Ok(_)) => {}
                }
            }
            return Err(err);
        }

        let budget = Duration::from_secs(2);
        if dst_sftp.fsync {
            if interrupt == Some(SHUTDOWN) {
                let _ = tokio::time::timeout(budget, dst_sftp.raw.fsync(&write_handle))
                    .await;
            } else if let Err(e) = dst_sftp.raw.fsync(&write_handle).await {
                let _ = tokio::time::timeout(budget, dst_sftp.raw.close(write_handle)).await;
                return Err(e.to_string());
            }
        }
        if interrupt == Some(SHUTDOWN) {
            let _ = tokio::time::timeout(budget, dst_sftp.raw.close(write_handle)).await;
        } else {
            dst_sftp
                .raw
                .close(write_handle)
                .await
                .map_err(|e| e.to_string())?;
        }

        step.offset = acked;
        job.sync_step(step_index, step, completed, skipped);
        job.progress(service, completed + acked, 0.);

        drop(_streaming);
        if let Some(reason) = interrupt {
            if reason == SHUTDOWN {
                let _ = self.persist_blocking().await;
            } else {
                self.persist_blocking().await?;
            }
            return Err(reason.into());
        }
        match job.desired.load(Ordering::SeqCst) {
            3 => {
                let _ = self.persist_blocking().await;
                return Err(SHUTDOWN.into());
            }
            2 => return Err("传输已取消".into()),
            1 => {
                self.persist_blocking().await?;
                return Err(REOPEN.into());
            }
            _ => {}
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_to_local(
        self: &Arc<Self>,
        service: &Arc<Service>,
        job: &Job,
        step_index: usize,
        step: &mut Step,
        completed: u64,
        skipped: u64,
        src_sftp: &Arc<TransferSftp>,
        part_path: &str,
    ) -> Result<(), String> {
        let _streaming = StreamingGuard::new(&job.streaming);
        let mut local_file = fs::OpenOptions::new()
            .write(true)
            .open(part_path)
            .await
            .map_err(|e| e.to_string())?;
        local_file
            .seek(SeekFrom::Start(step.offset))
            .await
            .map_err(|e| e.to_string())?;
        let src_handle = src_sftp
            .raw
            .open(&step.source.path, OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|e| e.to_string())?
            .handle;

        let mut effective_read_len = (src_sftp.read_len as u64).min(CHUNK as u64).max(1);
        let mut submitted = step.offset;
        let mut written = step.offset;
        let mut in_flight: VecDeque<(u64, u64, JoinHandle<Result<Vec<u8>, String>>)> =
            VecDeque::new();
        let mut report = Instant::now();
        let mut report_bytes = written;
        let mut last_persist = Instant::now();
        let mut last_persisted_offset = written;
        let mut interrupt: Option<&'static str> = None;
        let mut stream_error: Option<String> = None;

        loop {
            if stream_error.is_none() && interrupt.is_none() {
                match job.desired.load(Ordering::SeqCst) {
                    1 => interrupt = Some(REOPEN),
                    3 => interrupt = Some(SHUTDOWN),
                    2 => stream_error = Some("传输已取消".into()),
                    _ => {}
                }
            }

            while stream_error.is_none()
                && interrupt.is_none()
                && submitted < step.stamp.size
                && in_flight.len() < MAX_IN_FLIGHT
            {
                let req_len = (step.stamp.size - submitted).min(effective_read_len) as u32;
                let raw = src_sftp.raw.clone();
                let handle = src_handle.clone();
                let off = submitted;
                let task = tokio::spawn(async move {
                    match raw.read(handle, off, req_len).await {
                        Ok(d) => Ok(d.data),
                        Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                            Ok(Vec::new())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                });
                in_flight.push_back((off, req_len as u64, task));
                submitted += req_len as u64;
            }

            if let Some((off, req_len, task)) = in_flight.pop_front() {
                if interrupt == Some(SHUTDOWN) {
                    in_flight.clear();
                    let _ = task;
                    break;
                }
                if stream_error.is_some() {
                    continue;
                }
                if off != written {
                    continue;
                }
                match task.await.map_err(|e| e.to_string()).and_then(|r| r) {
                    Ok(data) => {
                        if data.is_empty() {
                            stream_error = Some("来源文件在传输期间缩短".into());
                            in_flight.clear();
                            continue;
                        }
                        let take = (data.len() as u64).min(step.stamp.size - written);
                        if let Err(e) = local_file.write_all(&data[..take as usize]).await {
                            stream_error = Some(e.to_string());
                            in_flight.clear();
                            continue;
                        }
                        written += take;
                        step.offset = written;
                        if take < req_len && written < step.stamp.size {
                            effective_read_len = effective_read_len.min(take.max(1));
                            let gap_end = (off + req_len).min(step.stamp.size);
                            while written < gap_end {
                                match job.desired.load(Ordering::SeqCst) {
                                    1 => interrupt = Some(REOPEN),
                                    3 => interrupt = Some(SHUTDOWN),
                                    2 => stream_error = Some("传输已取消".into()),
                                    _ => {}
                                }
                                if stream_error.is_some() || interrupt.is_some() {
                                    break;
                                }
                                let chunk = (gap_end - written).min(effective_read_len) as u32;
                                let gap_data = match src_sftp
                                    .raw
                                    .read(src_handle.as_bytes(), written, chunk)
                                    .await
                                {
                                    Ok(d) => d.data,
                                    Err(SftpError::Status(s))
                                        if s.status_code == StatusCode::Eof =>
                                    {
                                        Vec::new()
                                    }
                                    Err(e) => {
                                        stream_error = Some(e.to_string());
                                        break;
                                    }
                                };
                                if gap_data.is_empty() {
                                    stream_error = Some("来源文件在传输期间缩短".into());
                                    break;
                                }
                                let gap_take = (gap_data.len() as u64).min(gap_end - written);
                                if let Err(e) =
                                    local_file.write_all(&gap_data[..gap_take as usize]).await
                                {
                                    stream_error = Some(e.to_string());
                                    break;
                                }
                                written += gap_take;
                                step.offset = written;
                                if gap_take < chunk as u64 {
                                    effective_read_len = effective_read_len.min(gap_take.max(1));
                                }
                            }
                            if stream_error.is_some() || interrupt.is_some() {
                                in_flight.clear();
                                continue;
                            }
                        }
                        if report.elapsed() >= Duration::from_millis(150)
                            || written == step.stamp.size
                        {
                            job.progress(
                                service,
                                completed + written,
                                (written - report_bytes) as f64
                                    / report.elapsed().as_secs_f64().max(0.001),
                            );
                            report = Instant::now();
                            report_bytes = written;
                        }
                        if last_persist.elapsed() >= PERSIST_INTERVAL
                            || written.saturating_sub(last_persisted_offset) >= PERSIST_BYTES
                        {
                            job.sync_step(step_index, step, completed, skipped);
                            self.request_persist();
                            last_persist = Instant::now();
                            last_persisted_offset = written;
                        }
                    }
                    Err(err) => {
                        stream_error = Some(err);
                        in_flight.clear();
                    }
                }
            } else {
                break;
            }
        }

        let _ = tokio::time::timeout(Duration::from_secs(2), src_sftp.raw.close(src_handle)).await;
        if interrupt == Some(SHUTDOWN) {
            let _ = tokio::time::timeout(Duration::from_secs(2), local_file.flush()).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), local_file.sync_data()).await;
        } else {
            if let Err(e) = local_file.flush().await {
                stream_error.get_or_insert_with(|| e.to_string());
            }
            if stream_error.is_none() {
                if let Err(e) = local_file.sync_data().await {
                    stream_error.get_or_insert_with(|| e.to_string());
                }
            }
        }
        let actual_len = local_file.metadata().await.ok().map(|m| m.len());
        drop(local_file);
        if let Some(len) = actual_len {
            if stream_error.is_none() && interrupt.is_none() && len != step.stamp.size {
                stream_error = Some("本地临时文件长度与来源不一致".into());
            }
            written = written.min(len);
        } else if stream_error.is_none() && interrupt.is_none() {
            stream_error = Some("无法校验本地临时文件长度".into());
        }

        step.offset = written;
        job.sync_step(step_index, step, completed, skipped);
        job.progress(service, completed + written, 0.);

        drop(_streaming);
        if let Some(err) = stream_error {
            return Err(err);
        }
        if let Some(reason) = interrupt {
            if reason == SHUTDOWN {
                let _ = self.persist_blocking().await;
            } else {
                self.persist_blocking().await?;
            }
            return Err(reason.into());
        }
        match job.desired.load(Ordering::SeqCst) {
            3 => {
                let _ = self.persist_blocking().await;
                return Err(SHUTDOWN.into());
            }
            2 => return Err("传输已取消".into()),
            1 => {
                self.persist_blocking().await?;
                return Err(REOPEN.into());
            }
            _ => {}
        }
        Ok(())
    }

    async fn conflict(
        self: &Arc<Self>,
        service: &Service,
        job: &Job,
        step: &Step,
    ) -> Result<String, String> {
        loop {
            let notified = job.wake.notified();
            job.ready().await?;
            let prompt = {
                let mut rt = job.runtime.lock().unwrap();
                let answer = rt.decision.take().or_else(|| {
                    self.decisions.lock().unwrap().get(&job.batch).cloned()
                });
                if let Some(value) = answer {
                    rt.state["conflictId"] = Value::Null;
                    return Ok(value);
                }
                if rt.state["status"] == "conflict" {
                    false
                } else {
                    rt.state["currentPath"] = json!(step.target.path);
                    rt.state["currentSource"] = json!(step.source.path);
                    true
                }
            };
            if prompt {
                job.update(service, "conflict", None);
                self.request_persist();
            }
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep(Duration::from_millis(250)) => {} }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn return_err_close_remote(
    dst_sftp: &Arc<TransferSftp>,
    write_handle: SftpHandle,
    remote_src: Option<(Arc<TransferSftp>, SftpHandle)>,
    in_flight: &mut VecDeque<(u64, u64, JoinHandle<Result<(), String>>)>,
    acked: u64,
    step: &mut Step,
    job: &Job,
    step_index: usize,
    completed: u64,
    skipped: u64,
    service: &Service,
) {
    while let Some((_, _, task)) = in_flight.pop_front() {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    if let Some((src_sftp, src_handle)) = remote_src {
        let _ = tokio::time::timeout(Duration::from_secs(2), src_sftp.raw.close(src_handle)).await;
    }
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        dst_sftp.raw.fsetstat(
            &write_handle,
            FileAttributes {
                size: Some(acked),
                ..FileAttributes::empty()
            },
        ),
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), dst_sftp.raw.close(write_handle)).await;
    step.offset = acked;
    job.sync_step(step_index, step, completed, skipped);
    job.progress(service, completed + acked, 0.);
}

async fn create_empty_part(target: &Disk, path: &str) -> Result<(), String> {
    match target {
        Disk::Local => {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        Disk::Remote(t) => {
            let handle = t
                .raw
                .open(
                    path,
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                    FileAttributes::empty(),
                )
                .await
                .map_err(|e| e.to_string())?
                .handle;
            t.raw.close(handle).await.map(|_| ()).map_err(|e| e.to_string())
        }
    }
}

impl Job {
    fn set_batch_paths(&self, source: &Location, target: &Location) {
        let mut rt = self.runtime.lock().unwrap();
        if rt.state["sourceCount"].is_number() {
            rt.state["currentPath"] = json!(source.path);
            rt.state["currentSource"] = json!(source.path);
            rt.state["currentTarget"] = json!(target.path);
        }
    }
    fn sync_prepared_plan(&self, plan: &Plan) {
        *self.snapshot.lock().unwrap() = plan.clone();
    }
    fn sync_step(&self, absolute_index: usize, step: &Step, completed: u64, skipped: u64) {
        let mut snap = self.snapshot.lock().unwrap();
        if let Some(target) = snap.steps.get_mut(absolute_index) {
            *target = step.clone();
        }
        snap.index = absolute_index;
        snap.completed = completed;
        snap.skipped = skipped;
    }
    fn advance_plan_snapshot(
        &self,
        _completed_index: usize,
        next_index: usize,
        completed: u64,
        skipped: u64,
        renamed_prefix: Option<(&str, &str)>,
    ) {
        let mut snap = self.snapshot.lock().unwrap();
        snap.index = next_index;
        snap.completed = completed;
        snap.skipped = skipped;
        if let Some((prefix, new_target)) = renamed_prefix {
            let old_len = prefix.len().saturating_sub(1);
            for next in snap.steps.iter_mut().skip(next_index) {
                if next.target.path.starts_with(prefix) {
                    next.target.path = format!("{new_target}{}", &next.target.path[old_len..]);
                } else {
                    break;
                }
            }
        }
    }
    fn check_active(&self) -> Result<(), String> {
        match self.desired.load(Ordering::SeqCst) {
            1 => Err(REOPEN.into()),
            2 => Err("传输已取消".into()),
            3 => Err(SHUTDOWN.into()),
            _ => Ok(()),
        }
    }
    async fn ready(&self) -> Result<(), String> {
        loop {
            let notified = self.wake.notified();
            match self.desired.load(Ordering::SeqCst) {
                0 => return Ok(()),
                2 => return Err("传输已取消".into()),
                3 => return Err(SHUTDOWN.into()),
                _ => notified.await,
            }
        }
    }
    fn set_skipped(&self, skipped: u64) {
        self.runtime.lock().unwrap().state["skipped"] = json!(skipped);
    }
    fn set_transferred_and_pause(&self, service: &Service, transferred: u64) {
        let mut rt = self.runtime.lock().unwrap();
        rt.elapsed.pause();
        let elapsed = rt.elapsed.total();
        rt.state["transferred"] = json!(transferred);
        rt.state["status"] = json!("paused");
        clear_transient_error(&mut rt.state);
        rt.state["speed"] = json!(0);
        rt.state["remaining"] = Value::Null;
        rt.state["elapsed"] = json!(elapsed);
        service.file_event(rt.state.clone());
    }
    fn update(&self, service: &Service, status: &str, error: Option<String>) {
        let mut rt = self.runtime.lock().unwrap();
        // A worker may still report its previous state as it drains.
        if rt.state["requiresNewDrag"] == true && !matches!(status, "completed" | "cancelled") {
            return;
        }
        self.update_locked(service, &mut rt, status, error);
    }
    fn update_locked(
        &self,
        service: &Service,
        rt: &mut JobRuntime,
        status: &str,
        error: Option<String>,
    ) {
        let desired = self.desired.load(Ordering::SeqCst);
        let effective_status =
            if ["running", "scanning", "waiting", "queued", "conflict"].contains(&status) && desired == 1 {
                "paused"
            } else {
                status
            };
        if matches!(effective_status, "running" | "scanning") {
            rt.elapsed.start();
        } else {
            rt.elapsed.pause();
        }
        let elapsed = rt.elapsed.total();
        rt.state["status"] = json!(effective_status);
        if effective_status == "conflict" {
            rt.state["conflictId"] = json!(uuid::Uuid::new_v4());
        } else if let Some(fields) = rt.state.as_object_mut() {
            fields.remove("conflictId");
            if !fields.contains_key("sourceCount") {
                fields.remove("currentSource");
            }
        }
        rt.state["error"] = json!(error);
        if effective_status == "paused" {
            mark_expired_drag(&mut rt.state);
        }
        rt.state["elapsed"] = json!(elapsed);
        if effective_status != "running" {
            rt.state["speed"] = json!(0);
            rt.state["remaining"] = Value::Null;
        }
        service.file_event(rt.state.clone());
    }
    fn progress(&self, service: &Service, transferred: u64, speed: f64) {
        let mut rt = self.runtime.lock().unwrap();
        let paused = self.desired.load(Ordering::SeqCst) != 0
            || rt.state["status"].as_str() != Some("running");
        let speed = if paused { 0. } else { speed };
        let elapsed = rt.elapsed.total();
        rt.state["transferred"] = json!(transferred);
        rt.state["speed"] = json!(speed);
        rt.state["elapsed"] = json!(elapsed);
        rt.state["remaining"] = json!(rt.state["total"]
            .as_u64()
            .filter(|_| !paused && speed > 0.)
            .map(|total| total
                .saturating_sub(transferred)
                .saturating_sub(rt.state["skipped"].as_u64().unwrap_or(0))
                as f64
                / speed));
        service.file_event(rt.state.clone());
    }
}

fn load_persisted(path: &Path) -> PersistedTransfers {
    let empty = PersistedTransfers {
        version: PERSIST_VERSION,
        jobs: Vec::new(),
        pending_cleanup: Vec::new(),
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return empty,
        Err(error) => {
            eprintln!("读取传输进度失败：{error}");
            return empty;
        }
    };
    match serde_json::from_slice::<PersistedTransfers>(&bytes) {
        Ok(parsed) if parsed.version == PERSIST_VERSION => parsed,
        Ok(_) => empty,
        Err(error) => {
            eprintln!("解析传输进度失败：{error}");
            empty
        }
    }
}
fn write_persisted(path: &Path, payload: &PersistedTransfers) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(payload).map_err(|e| e.to_string())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = path.with_file_name(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}
fn resume_windows(length: u64) -> Vec<(u64, u64)> {
    if length == 0 {
        return Vec::new();
    }
    if length <= FULL_HASH_LIMIT {
        return vec![(0, length)];
    }
    let tail_start = length.saturating_sub(SAMPLE_WINDOW);
    let mut ranges = [
        0,
        length / 4,
        length / 2,
        (length / 4).saturating_mul(3),
        tail_start,
    ]
    .into_iter()
    .map(|start| {
        let end = start.saturating_add(SAMPLE_WINDOW).min(length);
        (start, end)
    })
    .filter(|(start, end)| end > start)
    .collect::<Vec<_>>();
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some((_, last_end)) = merged.last_mut() {
            if start <= *last_end {
                *last_end = (*last_end).max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
        .into_iter()
        .map(|(start, end)| (start, end - start))
        .collect()
}
async fn verify_resume_prefix(
    reader: &mut RangeReader,
    writer: &mut RangeReader,
    length: u64,
    job: &Job,
) -> Result<(), String> {
    let windows = resume_windows(length);
    if windows.is_empty() {
        return Ok(());
    }
    if reader.hash_windows(&windows, job).await? != writer.hash_windows(&windows, job).await? {
        return Err("续传内容与来源不一致，请取消后重新传输".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_width_keeps_small_selections_independent_and_respects_available_slots() {
        assert!(roots_per_job(0, MAX_JOBS).is_err());
        assert!(roots_per_job(1, 0).is_err());
        assert_eq!(roots_per_job(256, MAX_JOBS).unwrap(), 1);
        for n in [2usize, 256, 257, 512, 513, 3000, 15000] {
            for slots in [1, 2, 10, 32, MAX_JOBS] {
                let width = roots_per_job(n, slots).unwrap();
                assert!(n.div_ceil(width) <= slots);
                if n <= slots * ROOTS_PER_BATCH {
                    assert!(width <= ROOTS_PER_BATCH);
                }
            }
        }
    }

    #[test]
    fn changed_ssh_target_expires_only_temporary_native_drops() {
        let mut drag = json!({"nativeDrop": true, "error": CHANGED_TARGET});
        let mut download = json!({"nativeDrop": false, "error": CHANGED_TARGET});
        let mut paused = json!({"nativeDrop": true, "error": null});
        for state in [&mut drag, &mut download, &mut paused] {
            clear_transient_error(state);
            clear_transient_error(state);
        }
        assert_eq!(drag["error"], EXPIRED_DRAG);
        assert_eq!(drag["requiresNewDrag"], true);
        assert_eq!(download["error"], CHANGED_TARGET);
        assert!(download["requiresNewDrag"].is_null());
        assert!(paused["requiresNewDrag"].is_null());
    }

    #[test]
    fn pending_batch_survives_restart_before_scan_and_legacy_plans_still_load() {
        let legacy = json!({"steps":[],"index":0,"completed":0,"skipped":0,"prepared":false});
        let mut plan: Plan = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(&plan).unwrap(), legacy);
        plan.extra_roots.push((
            Location { profile_id: Some("alpha".into()), file_target: Some("alpha-route".into()), path: "/data/a".into() },
            Location { profile_id: Some("beta".into()), file_target: Some("beta-route".into()), path: "/work/a".into() },
        ));
        let persisted = serde_json::to_value(plan.to_persisted()).unwrap();
        let restored: Plan = serde_json::from_value(persisted).unwrap();
        assert_eq!(plan.extra_roots, restored.extra_roots);
    }

    fn test_job(id: &str, status: &str, path: &str, part: Option<&str>) -> Arc<Job> {
        let source = Location {
            profile_id: None,
            file_target: None,
            path: path.into(),
        };
        let target = Location {
            profile_id: Some("alpha".into()),
            file_target: Some("alpha-route".into()),
            path: "/remote/file.bin".into(),
        };
        let step = Step {
            source: source.clone(),
            target: target.clone(),
            stamp: Stamp {
                size: 1024,
                modified: Some(1),
                kind: 0,
            },
            offset: 512,
            part: part.map(|p| Location {
                profile_id: Some("alpha".into()),
                file_target: Some("alpha-route".into()),
                path: p.into(),
            }),
            approved: true,
            baseline: None,
            skipped: false,
            finalizing: false,
        };
        let plan = Plan {
            extra_roots: Vec::new(),
            steps: vec![step],
            index: 0,
            completed: 0,
            skipped: 0,
            prepared: true,
        };
        Arc::new(Job {
            id: id.into(),
            source,
            target,
            batch: "batch".into(),
            runtime: Mutex::new(JobRuntime {
                state: json!({
                    "id": id,
                    "name": "file.bin",
                    "status": status,
                    "transferred": 512,
                    "total": 1024,
                    "skipped": 0,
                    "createdAt": 1000,
                    "error": if status == "failed" { json!("disk full") } else { Value::Null },
                }),
                elapsed: Elapsed::from_saved(12.5),
                decision: None,
            }),
            desired: AtomicU8::new(0),
            running: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            wake: Notify::new(),
            plan: AsyncMutex::new(plan.clone()),
            snapshot: Mutex::new(plan),
        })
    }

    #[test]
    fn remote_names_cannot_escape_local_download_directory() {
        let root = Location {
            profile_id: None,
            file_target: None,
            path: std::env::temp_dir().to_string_lossy().into_owned(),
        };
        for bad in ["..", "../escape", "/escape"] {
            assert!(root.child(bad).is_err());
        }
        if cfg!(windows) {
            for bad in ["C:\\escape", "a\\b", "file:stream", "a."] {
                assert!(root.child(bad).is_err());
            }
        }
        assert!(root.child("中文.py").is_ok());
    }

    #[tokio::test]
    async fn resume_verification_hashes_full_small_and_sampled_large_prefixes() {
        let job = test_job("hash", "running", "C:\\tmp\\a.bin", None);
        let small = vec![0x5au8; 2 * 1024 * 1024];
        let mut small_bad = small.clone();
        small_bad[1_111_111] ^= 0xff;
        let mut r1 = RangeReader::Memory(small.clone());
        let mut w1 = RangeReader::Memory(small.clone());
        verify_resume_prefix(&mut r1, &mut w1, small.len() as u64, &job)
            .await
            .unwrap();

        let mut r2 = RangeReader::Memory(small);
        let mut w2 = RangeReader::Memory(small_bad);
        assert!(
            verify_resume_prefix(&mut r2, &mut w2, (2 * 1024 * 1024) as u64, &job)
                .await
                .is_err()
        );

        let large_len = 40 * 1024 * 1024usize;
        let windows = resume_windows(large_len as u64);
        assert_eq!(windows.iter().map(|(_, l)| *l).sum::<u64>(), 5 * SAMPLE_WINDOW);
        let large = vec![0x33u8; large_len];
        let mut lr = RangeReader::Memory(large.clone());
        let mut lw = RangeReader::Memory(large.clone());
        verify_resume_prefix(&mut lr, &mut lw, large_len as u64, &job)
            .await
            .unwrap();

        for tamper in [
            0,
            large_len / 4,
            large_len / 2,
            (large_len / 4) * 3,
            large_len - 1,
        ] {
            let mut bad = large.clone();
            bad[tamper] ^= 0x01;
            let mut br = RangeReader::Memory(large.clone());
            let mut bw = RangeReader::Memory(bad);
            assert!(
                verify_resume_prefix(&mut br, &mut bw, large_len as u64, &job)
                    .await
                    .is_err(),
                "tamper at {tamper} must be rejected"
            );
        }
    }

    #[test]
    fn an_unconsumed_overwrite_answer_does_not_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("transfers.json");
        let transfers = Transfers::new(Some(storage.clone()));
        let job = test_job("pending", "conflict", "source", None);
        {
            let mut rt = job.runtime.lock().unwrap();
            rt.state["conflictId"] = json!("old");
            rt.decision = Some("overwrite".into());
        }
        transfers.jobs.lock().unwrap().insert(job.id.clone(), job);
        transfers.persist().unwrap();
        let mut stored: Value = serde_json::from_slice(&std::fs::read(&storage).unwrap()).unwrap();
        let saved = &mut stored["jobs"][0];
        assert!(saved.get("decision").is_none());
        assert!(saved["state"].get("conflictId").is_none());
        // A queue from an older version can still contain a pending answer.
        saved["decision"] = json!("overwrite");
        std::fs::write(&storage, serde_json::to_vec(&stored).unwrap()).unwrap();
        let restored = Transfers::new(Some(storage));
        let jobs = restored.jobs.lock().unwrap();
        let rt = jobs["pending"].runtime.lock().unwrap();
        assert_eq!(rt.state["status"], "paused");
        assert!(rt.decision.is_none());
    }

    #[test]
    fn persisted_transfers_roundtrip_restores_paused_and_failed_and_cleans_empty() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("transfers.json");
        let transfers = Transfers::new(Some(storage.clone()));
        {
            let mut jobs = transfers.jobs.lock().unwrap();
            jobs.insert(
                "running-job".into(),
                test_job("running-job", "running", "C:\\tmp\\r.bin", Some("/remote/.lion-1.part")),
            );
            jobs.insert(
                "failed-job".into(),
                test_job("failed-job", "failed", "C:\\tmp\\f.bin", Some("/remote/.lion-2.part")),
            );
            jobs.insert(
                "done-job".into(),
                test_job("done-job", "completed", "C:\\tmp\\d.bin", None),
            );
        }
        transfers.queue_cleanup(Location {
            profile_id: Some("alpha".into()),
            file_target: Some("alpha-route".into()),
            path: "/remote/.lion-orphan.part".into(),
        });
        transfers.persist().unwrap();
        assert!(storage.exists());

        let reloaded = Transfers::new(Some(storage.clone()));
        assert_eq!(reloaded.pending_cleanup.lock().unwrap().len(), 1);
        let jobs = reloaded.jobs.lock().unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(!jobs.contains_key("done-job"));

        let running = jobs.get("running-job").unwrap();
        assert_eq!(running.runtime.lock().unwrap().state["status"], "paused");
        assert_eq!(running.desired.load(Ordering::SeqCst), 1);
        assert_eq!(running.runtime.lock().unwrap().state["transferred"], 512);
        assert_eq!(
            running.snapshot.lock().unwrap().steps[0]
                .part
                .as_ref()
                .map(|p| p.path.as_str()),
            Some("/remote/.lion-1.part")
        );

        let failed = jobs.get("failed-job").unwrap();
        assert_eq!(failed.runtime.lock().unwrap().state["status"], "failed");
        assert_eq!(failed.runtime.lock().unwrap().state["error"], "disk full");
        drop(jobs);

        reloaded.jobs.lock().unwrap().clear();
        reloaded.pending_cleanup.lock().unwrap().clear();
        reloaded.persist().unwrap();
        assert!(!storage.exists());
    }

    #[test]
    fn multi_step_snapshot_advances_without_misindexing() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("transfers.json");
        let transfers = Transfers::new(Some(storage.clone()));
        let make_step = |name: &str| Step {
            source: Location {
                profile_id: None,
                file_target: None,
                path: format!("C:\\tmp\\{name}"),
            },
            target: Location {
                profile_id: Some("alpha".into()),
                file_target: Some("alpha-route".into()),
                path: format!("/remote/{name}"),
            },
            stamp: Stamp {
                size: 100,
                modified: Some(1),
                kind: 0,
            },
            offset: 0,
            part: None,
            approved: false,
            baseline: None,
            skipped: false,
            finalizing: false,
        };
        let plan = Plan {
            extra_roots: Vec::new(),
            steps: vec![make_step("a.bin"), make_step("b.bin"), make_step("c.bin")],
            index: 0,
            completed: 0,
            skipped: 0,
            prepared: true,
        };
        let job = test_job("multi", "running", "C:\\tmp\\dir", None);
        job.sync_prepared_plan(&plan);
        job.advance_plan_snapshot(0, 1, 100, 0, None);
        let mut step1 = make_step("b.bin");
        step1.offset = 42;
        step1.part = Some(Location {
            profile_id: Some("alpha".into()),
            file_target: Some("alpha-route".into()),
            path: "/remote/.lion-b.part".into(),
        });
        job.sync_step(1, &step1, 100, 0);
        transfers.jobs.lock().unwrap().insert("multi".into(), job);
        transfers.persist().unwrap();

        let reloaded = Transfers::new(Some(storage));
        let jobs = reloaded.jobs.lock().unwrap();
        let restored = jobs.get("multi").unwrap();
        let snap = restored.snapshot.lock().unwrap();
        assert_eq!(snap.steps.len(), 2);
        assert_eq!(snap.steps[0].target.path, "/remote/b.bin");
        assert_eq!(snap.steps[0].offset, 42);
        assert_eq!(
            snap.steps[0].part.as_ref().map(|p| p.path.as_str()),
            Some("/remote/.lion-b.part")
        );
        assert_eq!(snap.steps[1].target.path, "/remote/c.bin");
    }

    #[test]
    fn directory_retry_retains_remaining_steps_after_prior_completion() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("transfers.json");
        let transfers = Transfers::new(Some(storage.clone()));
        let make_step = |name: &str| Step {
            source: Location {
                profile_id: None,
                file_target: None,
                path: format!("C:\\tmp\\{name}"),
            },
            target: Location {
                profile_id: Some("alpha".into()),
                file_target: Some("alpha-route".into()),
                path: format!("/remote/{name}"),
            },
            stamp: Stamp {
                size: 100,
                modified: Some(1),
                kind: 0,
            },
            offset: 0,
            part: None,
            approved: false,
            baseline: None,
            skipped: false,
            finalizing: false,
        };
        let mut plan = Plan {
            extra_roots: Vec::new(),
            steps: vec![make_step("a.bin"), make_step("b.bin"), make_step("c.bin")],
            index: 0,
            completed: 0,
            skipped: 0,
            prepared: true,
        };
        let job = test_job("retry-multi", "running", "C:\\tmp\\dir", None);
        job.sync_prepared_plan(&plan);

        // Complete step 0, fail at step 1, trigger retry sync_prepared_plan with plan.index == 1.
        plan.index = 1;
        plan.completed = 100;
        job.advance_plan_snapshot(0, 1, 100, 0, None);
        job.sync_prepared_plan(&plan);

        // Now complete step 1 on retry while live plan.index == 1 -> advance to step 2 ("c.bin").
        let mut step1 = plan.steps[1].clone();
        step1.offset = 100;
        job.sync_step(1, &step1, 100, 0);
        plan.index = 2;
        plan.completed = 200;
        job.advance_plan_snapshot(1, 2, 200, 0, None);

        transfers.jobs.lock().unwrap().insert("retry-multi".into(), job);
        transfers.persist().unwrap();

        let reloaded = Transfers::new(Some(storage));
        let jobs = reloaded.jobs.lock().unwrap();
        let restored = jobs.get("retry-multi").unwrap();
        let snap = restored.snapshot.lock().unwrap();
        assert_eq!(snap.steps.len(), 1);
        assert_eq!(snap.completed, 200);
        assert_eq!(snap.steps[0].target.path, "/remote/c.bin");
    }

    #[test]
    fn profile_scoped_listing_and_ownership_filter_out_foreign_jobs() {
        let transfers = Transfers::new(None);
        let alpha = test_job("job-alpha", "paused", "C:\\tmp\\a.bin", None);
        let mut beta_job = Arc::try_unwrap(test_job("job-beta", "paused", "C:\\tmp\\b.bin", None))
            .ok()
            .unwrap();
        beta_job.target.profile_id = Some("beta".into());
        beta_job.runtime.lock().unwrap().state["target"]["profileId"] = json!("beta");
        let beta = Arc::new(beta_job);
        {
            let mut jobs = transfers.jobs.lock().unwrap();
            jobs.insert("job-alpha".into(), alpha);
            jobs.insert("job-beta".into(), beta);
        }
        let alpha_list = transfers.list_for_profile("alpha");
        let items = alpha_list.as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], "job-alpha");
        let one = json!({"action": "resolve", "all": false});
        let all = json!({"action": "resolve", "all": true});
        assert!(transfers.can_control("job-alpha", &one, "alpha"));
        assert!(!transfers.can_control("job-beta", &one, "alpha"));
        assert!(!transfers.can_control("missing", &one, "alpha"));
        assert!(!transfers.can_control("job-alpha", &all, "alpha"));
        transfers.jobs.lock().unwrap().remove("job-beta");
        assert!(transfers.can_control("job-alpha", &all, "alpha"));
    }
}
