//! Existing `data` files stay compatible, including native:v1 Windows DPAPI credentials.
use crate::{background, crypto, locale, model};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine,
};
use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

const FILES: [&str; 4] = [
    "profiles.json",
    "credentials.json",
    "known-hosts.json",
    "settings.json",
];
const SECRET_PREFIX: &str = "native:v1:";
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SkinManifest {
    default_skin: String,
    skins: Vec<String>,
}

fn skin_manifest() -> &'static SkinManifest {
    static MANIFEST: OnceLock<SkinManifest> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        let manifest: SkinManifest =
            serde_json::from_str(include_str!("../../src/themes/skins.json"))
                .expect("invalid bundled skin manifest");
        assert!(manifest.skins.contains(&manifest.default_skin));
        manifest
    })
}

struct StagedBackground {
    token: uuid::Uuid,
    file: String,
    path: PathBuf,
    digest: sha2::digest::Output<Sha256>,
}

pub struct Store {
    pub dir: PathBuf,
    pub profiles: Vec<Value>,
    pub settings: Value,
    appearance_revision: u64,
    background_revision: u64,
    staged_background: Option<StagedBackground>,
    secrets: Map<String, Value>,
    trusted_dirty: bool,
    trusted: Map<String, Value>,
    // Keep future/extension fields on disk without changing the public profile contract.
    original_profiles: HashMap<String, Value>,
}

fn read_json(dir: &Path, name: &str, fallback: Value) -> Result<Value, String> {
    match fs::read(dir.join(name)) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|error| format!("无法读取配置 {name}：{error}"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(fallback),
        Err(error) => Err(format!("无法读取配置 {name}：{error}")),
    }
}

fn object(value: Value, name: &str) -> Result<Map<String, Value>, String> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("无法读取配置 {name}：必须是 JSON 对象"))
}

fn keep_unknown(original: &Value, normalized: &Value) -> Value {
    match (original, normalized) {
        (Value::Object(previous), Value::Object(current)) => {
            let mut merged = previous.clone();
            if current.contains_key("authType") {
                for key in [
                    "sshConfigAlias",
                    "syncWithSshConfig",
                    "identityFiles",
                    "certificateFiles",
                    "certificateFile",
                    "identityAgent",
                    "identitiesOnly",
                    "strictHostKeyChecking",
                    "userKnownHostsFile",
                    "jumpHosts",
                ] {
                    merged.remove(key);
                }
            }
            for (key, value) in current {
                merged.insert(
                    key.clone(),
                    previous
                        .get(key)
                        .map_or_else(|| value.clone(), |old| keep_unknown(old, value)),
                );
            }
            Value::Object(merged)
        }
        (Value::Array(previous), Value::Array(current)) => Value::Array(
            current
                .iter()
                .map(|value| {
                    previous
                        .iter()
                        .find(|old| old.get("id").is_some() && old.get("id") == value.get("id"))
                        .map_or_else(|| value.clone(), |old| keep_unknown(old, value))
                })
                .collect(),
        ),
        _ => normalized.clone(),
    }
}

fn disabled_hosts(p: &Value) -> bool {
    matches!(
        p["userKnownHostsFile"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "nul" | "none" | "/dev/null"
    )
}
fn read_trusted(dir: &Path) -> Result<Map<String, Value>, String> {
    object(read_json(dir, FILES[2], json!({}))?, FILES[2])
}
impl Store {
    pub fn config_path(v: &Value) -> Result<Value, String> {
        let raw = if v.is_null() {
            ""
        } else {
            v.as_str().ok_or("SSH 配置路径格式不正确")?
        };
        if raw.encode_utf16().count() > 2048 || raw.chars().any(char::is_control) {
            return Err("SSH 配置路径格式不正确".into());
        }
        Ok(json!((!raw.trim().is_empty()).then_some(raw.trim())))
    }
    #[cfg(test)]
    fn set_config(&mut self, v: &Value) -> Result<(), String> {
        self.commit_ssh_sync(Some(&Self::config_path(v)?), &[])
    }
    // A changed route, its saved credentials and its restore flag must commit
    // together. No live transport is touched until persist succeeds.
    pub fn commit_ssh_sync(
        &mut self,
        path: Option<&Value>,
        updates: &[(&Value, bool)],
    ) -> Result<(), String> {
        let previous_profiles = self.profiles.clone();
        let previous_secrets = self.secrets.clone();
        let previous_settings = self.settings.clone();
        let result = (|| {
            if let Some(path) = path {
                self.settings["sshConfigPath"] = path.clone();
            }
            for &(profile, forget) in updates {
                let id = self.stage_profile(profile, None)?;
                if forget {
                    if let Some(ids) = self.settings.get_mut("connectedProfileIds").and_then(Value::as_array_mut) {
                        ids.retain(|saved| saved != &id);
                    }
                }
            }
            self.persist()
        })();
        if result.is_err() {
            self.profiles = previous_profiles;
            self.secrets = previous_secrets;
            self.settings = previous_settings;
        }
        result
    }
    pub fn synced(&self, p: &Value) -> Result<Value, String> {
        self.synced_from(p, None)
    }
    pub fn synced_from(
        &self,
        p: &Value,
        batch: Option<&crate::ssh_config::Config>,
    ) -> Result<Value, String> {
        let Some(alias) = p["sshConfigAlias"]
            .as_str()
            .filter(|s| !s.is_empty() && p["syncWithSshConfig"] == true)
        else {
            return Ok(p.clone());
        };
        let fresh_config;
        let config = match batch {
            Some(config) => config,
            None => {
                fresh_config = crate::ssh_config::Config::load(&crate::ssh_config::path(&self.settings))?;
                &fresh_config
            }
        };
        if config.alias(alias).is_none() {
            let mut detached = p.clone();
            detached.as_object_mut().unwrap().remove("sshConfigAlias");
            detached["syncWithSshConfig"] = json!(false);
            return Ok(detached);
        }
        let mut fresh = config.draft(alias)?;
        let mut old = model::jump_hosts(p).to_vec();
        for hop in fresh["jumpHosts"].as_array_mut().unwrap() {
            if let Some(index) = old
                .iter()
                .position(|h| ["host", "port", "username"].iter().all(|k| h[k] == hop[k]))
            {
                hop["id"] = old.remove(index)["id"].clone();
            }
        }
        for field in [
            "id",
            "name",
            "autoReconnect",
            "gpu",
            "tunnels",
            "syncWithSshConfig",
            "sshConfigAlias",
        ] {
            fresh[field] = p[field].clone()
        }
        Ok(fresh)
    }
    #[cfg(test)]
    fn sync_profile(&mut self, id: &str) -> Result<Option<Value>, String> {
        let old = self.get(id)?;
        let new = self.synced(&old)?;
        if new == old {
            return Ok(None);
        }
        self.save(&new, None).map(Some)
    }

    pub fn open(dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&dir).map_err(|error| format!("无法创建 data 目录：{error}"))?;
        let saved = read_json(&dir, FILES[0], Value::Null)?;
        let secrets = object(read_json(&dir, FILES[1], json!({}))?, FILES[1])?;
        let init_trusted = saved.is_null()
            && matches!(
                fs::symlink_metadata(dir.join(FILES[2])),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
        let trusted = Map::new();
        let mut settings = Value::Object(object(read_json(&dir, FILES[3], json!({}))?, FILES[3])?);
        if !["light", "dark", "system"].contains(&settings["theme"].as_str().unwrap_or("")) {
            settings["theme"] = json!("system");
        }
        if !locale::PREFERENCES.contains(&settings["language"].as_str().unwrap_or("")) {
            settings["language"] = json!("system");
        }
        if settings.get("sshConfigPath").is_none() {
            settings["sshConfigPath"] = Value::Null;
        }
        let manifest = skin_manifest();
        if !manifest
            .skins
            .iter()
            .any(|skin| settings["skin"].as_str() == Some(skin))
        {
            settings["skin"] = json!(manifest.default_skin);
        }
        if !settings["background"].is_object() {
            settings["background"] = json!({});
        }
        let image = &mut settings["background"];
        let valid_file = image["file"].as_str().is_some_and(|name| {
            background::managed_extension(name).is_some()
                && fs::symlink_metadata(dir.join(name)).is_ok_and(|info| {
                    info.is_file() && info.len() > 0 && info.len() <= background::LIMIT
                })
        });
        if !valid_file {
            image["file"] = Value::Null;
        }
        image["opacity"] = json!(image["opacity"].as_i64().unwrap_or(30).clamp(0, 100));
        image["blur"] = json!(image["blur"].as_i64().unwrap_or(45).clamp(0, 100));
        let mut profiles = Vec::new();
        let mut original_profiles = HashMap::new();
        if !saved.is_null() {
            let values = saved
                .as_array()
                .ok_or_else(|| "无法读取配置 profiles.json：必须是 JSON 数组".to_string())?;
            for value in values {
                let normalized = model::normalize_profile(value)
                    .map_err(|error| format!("无法读取配置 profiles.json：{error}"))?;
                original_profiles
                    .insert(normalized["id"].as_str().unwrap().to_owned(), value.clone());
                profiles.push(normalized);
            }
        }
        let mut store = Self {
            dir,
            profiles,
            settings,
            appearance_revision: 0,
            background_revision: 0,
            staged_background: None,
            secrets,
            trusted_dirty: init_trusted,
            trusted,
            original_profiles,
        };
        if saved.is_null() {
            store.persist()?;
        }
        store.clean_background_files();
        Ok(store)
    }

    pub fn public_profiles(&self) -> Vec<Value> {
        self.public_profiles_for(None)
    }
    pub fn public_profiles_for(&self, id: Option<&str>) -> Vec<Value> {
        self.profiles
            .iter()
            .filter(|profile| id.is_none_or(|id| profile["id"] == id))
            .map(|profile| {
                let mut profile = profile.clone();
                // Keep direct profiles on the existing metadata-only path: merely
                // opening the device list must not access their system keyring.
                if model::jump_hosts(&profile).is_empty() {
                    profile["hasSavedSecret"] = json!(self
                        .secrets
                        .get(profile["id"].as_str().unwrap_or(""))
                        .is_some_and(model::truthy));
                    return profile;
                }
                let saved = self.read_secret(profile["id"].as_str().unwrap_or(""));
                let relevant = if profile["authType"] == "password" {
                    "password"
                } else {
                    "passphrase"
                };
                // An unreadable legacy secret still exists. Keep its marker so the
                // connection reports the decryption error instead of silently replacing it.
                profile["hasSavedSecret"] = json!(saved.as_ref().map_or(true, |saved| saved
                    [relevant]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                    || profile["authType"] == "auto" && model::truthy(&saved["password"])));
                let saved = saved.unwrap_or(json!({}));
                if let Some(hops) = profile["jumpHosts"].as_array_mut() {
                    for hop in hops {
                        let relevant = if hop["authType"] == "password" {
                            "password"
                        } else {
                            "passphrase"
                        };
                        hop["hasSavedSecret"] = json!(
                            saved["jumpHosts"][hop["id"].as_str().unwrap_or("")][relevant]
                                .as_str()
                                .is_some_and(|s| !s.is_empty())
                                || hop["authType"] == "auto"
                                    && model::truthy(
                                        &saved["jumpHosts"][hop["id"].as_str().unwrap()]
                                            ["password"]
                                    )
                        );
                    }
                }
                profile
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Result<Value, String> {
        self.profiles
            .iter()
            .find(|profile| profile["id"] == id)
            .cloned()
            .ok_or_else(|| "设备不存在".into())
    }

    pub fn save(&mut self, input: &Value, secret: Option<&Value>) -> Result<Value, String> {
        let previous_profiles = self.profiles.clone();
        let previous_secrets = self.secrets.clone();
        let id = self.stage_profile(input, secret)?;
        if let Err(error) = self.persist() {
            self.profiles = previous_profiles;
            self.secrets = previous_secrets;
            return Err(error);
        }
        self.public_profiles_for(Some(&id))
            .into_iter()
            .find(|value| value["id"] == id)
            .ok_or_else(|| "设备不存在".into())
    }

    fn stage_profile(&mut self, input: &Value, secret: Option<&Value>) -> Result<String, String> {
        let profile = model::normalize_profile(input)?;
        let id = profile["id"].as_str().unwrap().to_owned();
        // Stage all remembered hop/target credentials together before changing memory or disk.
        let old = self.profiles.iter().find(|p| p["id"] == id);
        let same_logins = old.is_some_and(|old| {
            model::same_login(old, &profile)
                && model::jump_hosts(old).len() == model::jump_hosts(&profile).len()
                && model::jump_hosts(&profile).iter().all(|hop| {
                    model::jump_hosts(old)
                        .iter()
                        .any(|prior| prior["id"] == hop["id"] && model::same_login(prior, hop))
                })
        });
        let credential_edit = secret.is_some_and(|secret| {
            secret["remember"].is_boolean()
                || secret["jumpHosts"]
                    .as_object()
                    .is_some_and(|hops| hops.values().any(|hop| hop["remember"].is_boolean()))
        });
        // Retain the encrypted bundle when only names, order, monitors or tunnels
        // change; these changes do not need to rewrite stored credentials.
        if !same_logins || credential_edit {
            let saved = self.read_secret(&id).or_else(|error| {
                let replaces_all = model::connection_endpoints(&profile)
                    .iter()
                    .enumerate()
                    .all(|(index, endpoint)| {
                        let supplied = if index == model::jump_hosts(&profile).len() {
                            secret
                        } else {
                            secret
                                .and_then(|v| v["jumpHosts"].get(endpoint["id"].as_str().unwrap()))
                        };
                        let relevant = if endpoint["authType"] == "password" {
                            "password"
                        } else {
                            "passphrase"
                        };
                        supplied.is_some_and(|v| {
                            v["remember"] == false
                                || v[relevant].as_str().is_some_and(|s| !s.is_empty())
                        })
                    });
                if replaces_all {
                    Ok(json!({}))
                } else {
                    Err(error)
                }
            })?;
            let mut remembered = json!({});
            for (index, endpoint) in model::connection_endpoints(&profile).iter().enumerate() {
                let is_target = index == model::jump_hosts(&profile).len();
                let hop_id = endpoint["id"].as_str().unwrap_or("");
                let previous_endpoint = old.and_then(|p| {
                    if is_target {
                        Some(p)
                    } else {
                        model::jump_hosts(p).iter().find(|h| h["id"] == hop_id)
                    }
                });
                let previous = if previous_endpoint.is_some_and(|p| model::same_login(p, endpoint))
                {
                    if is_target {
                        saved.clone()
                    } else {
                        saved["jumpHosts"][hop_id].clone()
                    }
                } else {
                    json!({})
                };
                let input = if is_target {
                    secret
                } else {
                    secret.and_then(|s| s["jumpHosts"].get(hop_id))
                };
                let fields: &[&str] = match endpoint["authType"].as_str() {
                    Some("password") => &["password"],
                    Some("auto") => &["passphrase", "password"],
                    _ => &["passphrase"],
                };
                for &relevant in fields {
                    let plain = if input.is_some_and(|s| s["remember"] == false) {
                        None
                    } else {
                        if let Some(value) =
                            input.and_then(|s| s.get(relevant)).filter(|v| !v.is_null())
                        {
                            if !value.is_string()
                                || value.as_str().unwrap().encode_utf16().count() > 4096
                            {
                                return Err("凭据格式不正确".into());
                            }
                        }
                        let replacement = input
                            .filter(|s| s["remember"] == true)
                            .and_then(|s| s[relevant].as_str())
                            .filter(|s| !s.is_empty());
                        replacement
                            .or_else(|| previous[relevant].as_str().filter(|s| !s.is_empty()))
                    };
                    if let Some(plain) = plain {
                        if is_target {
                            remembered[relevant] = json!(plain);
                        } else {
                            if remembered["jumpHosts"].is_null() {
                                remembered["jumpHosts"] = json!({});
                            }
                            remembered["jumpHosts"][hop_id][relevant] = json!(plain);
                        }
                    }
                }
            }
            let encoded = if remembered.as_object().unwrap().is_empty() {
                None
            } else {
                let encrypted = crypto::transform("encrypt", &remembered.to_string())?;
                if encrypted.is_empty() {
                    return Err("系统加密未返回有效凭据".into());
                }
                Some(json!(format!("{SECRET_PREFIX}{encrypted}")))
            };
            if let Some(encoded) = encoded {
                self.secrets.insert(id.clone(), encoded);
            } else {
                self.secrets.remove(&id);
            }
        }
        if let Some(index) = self.profiles.iter().position(|value| value["id"] == id) {
            self.profiles[index] = profile;
        } else {
            self.profiles.push(profile);
        }
        Ok(id)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        self.get(id)?;
        let previous_profiles = self.profiles.clone();
        let previous_secrets = self.secrets.clone();
        let previous_settings = self.settings.clone();
        self.profiles.retain(|profile| profile["id"] != id);
        self.secrets.remove(id);
        if self.settings.get("connectedProfileIds").is_some() {
            self.settings["connectedProfileIds"] = json!(self.connected_profile_ids());
        }
        if let Err(error) = self.persist() {
            self.profiles = previous_profiles;
            self.secrets = previous_secrets;
            self.settings = previous_settings;
            return Err(error);
        }
        self.original_profiles.remove(id);
        Ok(())
    }

    pub fn reorder(&mut self, ids: &[String]) -> Result<Vec<Value>, String> {
        let mut seen = std::collections::HashSet::new();
        let mut reordered = Vec::with_capacity(self.profiles.len());
        for id in ids {
            if seen.insert(id.as_str()) {
                if let Some(profile) = self
                    .profiles
                    .iter()
                    .find(|profile| profile["id"].as_str() == Some(id.as_str()))
                {
                    reordered.push(profile.clone());
                }
            }
        }
        for profile in &self.profiles {
            let id = profile["id"].as_str().unwrap_or("");
            if seen.insert(id) {
                reordered.push(profile.clone());
            }
        }
        let unchanged = self
            .profiles
            .iter()
            .map(|profile| profile["id"].as_str())
            .eq(reordered.iter().map(|profile| profile["id"].as_str()));
        if unchanged {
            return Ok(self.public_profiles());
        }
        let previous_profiles = self.profiles.clone();
        self.profiles = reordered;
        if let Err(error) = self.persist() {
            self.profiles = previous_profiles;
            return Err(error);
        }
        Ok(self.public_profiles())
    }

    pub fn connected_profile_ids(&self) -> Vec<String> {
        let saved = self.settings["connectedProfileIds"].as_array();
        self.profiles
            .iter()
            .filter_map(|profile| {
                let id = profile["id"].as_str()?;
                saved
                    .is_some_and(|ids| ids.iter().any(|value| value.as_str() == Some(id)))
                    .then(|| id.to_owned())
            })
            .collect()
    }

    pub fn set_connection_state(&mut self, id: &str, connected: bool) -> Result<(), String> {
        self.get(id)?;
        let mut ids = self.connected_profile_ids();
        if ids.iter().any(|saved| saved == id) == connected {
            return Ok(());
        }
        if connected {
            ids.push(id.to_owned());
        } else {
            ids.retain(|saved| saved != id);
        }
        let previous = self.settings.clone();
        self.settings["connectedProfileIds"] = json!(ids);
        if let Err(error) = self.persist() {
            self.settings = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_theme(&mut self, preference: &str) -> Result<(), String> {
        if !["light", "dark", "system"].contains(&preference) {
            return Err("请选择白天、夜晚或跟随系统".into());
        }
        let previous = self.settings.clone();
        self.settings["theme"] = json!(preference);
        if let Err(error) = self.persist() {
            self.settings = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_language(&mut self, preference: &str) -> Result<(), String> {
        if !locale::PREFERENCES.contains(&preference) {
            return Err("请选择中文、English 或跟随系统".into());
        }
        let previous = self.settings.clone();
        self.settings["language"] = json!(preference);
        if let Err(error) = self.persist() {
            self.settings = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn appearance(&self) -> Value {
        json!({
            "skin": self.settings["skin"],
            "revision": self.appearance_revision,
            "background": {
                "file": self.settings["background"]["file"],
                "opacity": self.settings["background"]["opacity"],
                "blur": self.settings["background"]["blur"],
                "revision": self.background_revision,
            },
        })
    }

    pub fn set_skin(&mut self, skin: &str) -> Result<(), String> {
        if !skin_manifest().skins.iter().any(|id| id == skin) {
            return Err("外观主题无效".into());
        }
        let mut settings = self.settings.clone();
        settings["skin"] = json!(skin);
        self.commit_appearance(settings)
    }

    pub fn set_background_opacity(&mut self, opacity: i64) -> Result<(), String> {
        let mut settings = self.settings.clone();
        settings["background"]["opacity"] = json!(opacity.clamp(0, 100));
        self.commit_appearance(settings)
    }

    pub fn set_background_blur(&mut self, blur: i64) -> Result<(), String> {
        let mut settings = self.settings.clone();
        settings["background"]["blur"] = json!(blur.clamp(0, 100));
        self.commit_appearance(settings)
    }

    pub fn stage_background(&mut self, extension: &str, bytes: &[u8]) -> Result<Value, String> {
        background::validate(extension, bytes)?;
        let token = uuid::Uuid::new_v4();
        let file = format!("background-{}.{}", token.simple(), extension);
        let path = stage_file(&self.dir.join(&file), bytes)?;
        let response = json!({"token":token.simple().to_string(),"file":file});
        let candidate = StagedBackground {
            token,
            file,
            path,
            digest: Sha256::digest(bytes),
        };
        if let Some(previous) = self.staged_background.replace(candidate) {
            self.remove_background_file(&previous.path);
        }
        Ok(response)
    }

    fn staged(&self, token: uuid::Uuid) -> Result<&StagedBackground, String> {
        self.staged_background
            .as_ref()
            .filter(|candidate| candidate.token == token)
            .ok_or_else(|| "背景图片已更改或不可用".into())
    }

    pub fn staged_background_bytes(&self, token: uuid::Uuid) -> Result<Vec<u8>, String> {
        let candidate = self.staged(token)?;
        let bytes = read_background_file(&candidate.path)?;
        if Sha256::digest(&bytes) != candidate.digest {
            return Err("背景图片已更改或不可用".into());
        }
        Ok(bytes)
    }

    pub fn commit_background(&mut self, token: uuid::Uuid) -> Result<(), String> {
        // The bytes committed must match the staged bytes the renderer decoded.
        self.staged_background_bytes(token)?;
        let candidate = self.staged(token)?;
        let target = self.dir.join(&candidate.file);
        fs::rename(&candidate.path, &target).map_err(|error| error.to_string())?;
        let candidate = self.staged_background.take().unwrap();
        let old = self.settings["background"]["file"]
            .as_str()
            .map(|name| self.dir.join(name));
        let mut settings = self.settings.clone();
        settings["background"]["file"] = json!(candidate.file);
        if let Err(error) = self.commit_appearance(settings) {
            self.remove_background_file(&target);
            return Err(error);
        }
        self.background_revision += 1;
        if let Some(old) = old {
            self.remove_background_file(&old);
        }
        Ok(())
    }

    pub fn discard_background(&mut self, token: uuid::Uuid) {
        if self.staged(token).is_ok() {
            let candidate = self.staged_background.take().unwrap();
            self.remove_background_file(&candidate.path);
        }
    }

    pub fn clear_background(&mut self) -> Result<(), String> {
        if let Some(old) = self.settings["background"]["file"]
            .as_str()
            .map(|name| self.dir.join(name))
        {
            let mut settings = self.settings.clone();
            settings["background"]["file"] = Value::Null;
            self.commit_appearance(settings)?;
            self.background_revision += 1;
            self.remove_background_file(&old);
        }
        if let Some(candidate) = self.staged_background.take() {
            self.remove_background_file(&candidate.path);
        }
        Ok(())
    }

    pub fn background_bytes(&self, revision: u64) -> Result<Vec<u8>, String> {
        let name = self.settings["background"]["file"]
            .as_str()
            .filter(|_| revision == self.background_revision)
            .ok_or("背景图片已更改或不可用")?;
        let extension = background::managed_extension(name).ok_or("背景图片已更改或不可用")?;
        let bytes = read_background_file(&self.dir.join(name))?;
        background::validate(extension, &bytes)?;
        Ok(bytes)
    }

    fn commit_appearance(&mut self, settings: Value) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|error| error.to_string())?;
        atomic_write(&self.dir.join(FILES[3]), &bytes)?;
        self.settings = settings;
        self.appearance_revision += 1;
        Ok(())
    }

    fn clean_background_files(&self) {
        let current = self.settings["background"]["file"].as_str();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if current != Some(name)
                && (background::managed_extension(name).is_some()
                    || background::managed_temporary_name(name))
                && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                self.remove_background_file(&entry.path());
            }
        }
    }

    fn remove_background_file(&self, path: &Path) {
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "Failed to remove managed background {}: {error}",
                    path.display()
                );
            }
        }
    }

    pub fn read_secret(&self, id: &str) -> Result<Value, String> {
        let Some(value) = self.secrets.get(id).filter(|value| model::truthy(value)) else {
            return Ok(json!({}));
        };
        let decoded = (|| {
            let encoded = value.as_str()?.strip_prefix(SECRET_PREFIX)?;
            let plaintext = crypto::transform("decrypt", encoded).ok()?;
            let data: Value = serde_json::from_str(&plaintext).ok()?;
            data.is_object().then_some(data)
        })();
        decoded.ok_or_else(|| "无法解密保存的凭据，请重新输入密码或密钥口令".into())
    }

    fn endpoint(profile: &Value) -> Result<String, String> {
        let host = profile["host"]
            .as_str()
            .ok_or_else(|| "服务器地址格式不正确".to_string())?;
        let port = profile["port"]
            .as_u64()
            .ok_or_else(|| "SSH 端口格式不正确".to_string())?;
        Ok(match profile["userKnownHostsFile"].as_str() {
            Some(path) => format!("{host}:{port}|{path}"),
            None => format!("{host}:{port}"),
        })
    }

    pub fn trust(&mut self, profile: &Value, fingerprint: &str) -> Result<(), String> {
        if disabled_hosts(profile) {
            return Ok(());
        }
        let endpoint = Self::endpoint(profile)?;
        self.trusted = read_trusted(&self.dir)?;
        if self.trusted.get(&endpoint) == Some(&json!([fingerprint])) {
            return Ok(());
        }
        self.trusted_dirty = true;
        let previous = self.trusted.clone();
        self.trusted.insert(endpoint, json!([fingerprint]));
        if let Err(error) = self.persist() {
            self.trusted_dirty = false;
            self.trusted = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn fingerprints(&self, profile: &Value) -> Result<Vec<String>, String> {
        if disabled_hosts(profile) {
            return Ok(vec![]);
        }
        if let Some(pinned) = read_trusted(&self.dir)?
            .get(&Self::endpoint(profile)?)
            .and_then(Value::as_array)
            .filter(|array| !array.is_empty())
        {
            return Ok(pinned
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect());
        }
        let file = profile["userKnownHostsFile"]
            .as_str()
            .map(|s| PathBuf::from(crate::ssh_config::expand(s)))
            .unwrap_or_else(|| crate::ssh_config::home().join(".ssh/known_hosts"));
        match fs::read_to_string(file) {
            Ok(data) => Ok(openssh_fingerprints(&data, profile)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(_) => Err("无法读取 SSH 主机指纹文件".into()),
        }
    }

    pub fn persist(&mut self) -> Result<(), String> {
        let profiles = Value::Array(
            self.profiles
                .iter()
                .map(|profile| {
                    self.original_profiles
                        .get(profile["id"].as_str().unwrap_or(""))
                        .map_or_else(
                            || profile.clone(),
                            |original| keep_unknown(original, profile),
                        )
                })
                .collect(),
        );
        let values = [
            profiles,
            Value::Object(self.secrets.clone()),
            Value::Object(self.trusted.clone()),
            self.settings.clone(),
        ];
        // Stage every write before replacing any file. Keep snapshots to restore a partial commit.
        let mut staged = Vec::new();
        let mut previous = Vec::new();
        let mut names = vec![];
        for (name, value) in FILES.iter().zip(values.iter()) {
            if *name == FILES[2] && !self.trusted_dirty {
                continue;
            }
            names.push(*name);
            let file = self.dir.join(name);
            let old = match fs::read(&file) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    cleanup(&staged);
                    return Err(format!("无法保存配置 {name}：{error}"));
                }
            };
            let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
            match stage_file(&file, &bytes) {
                Ok(temp) => {
                    previous.push(old);
                    staged.push(temp);
                }
                Err(error) => {
                    cleanup(&staged);
                    return Err(error);
                }
            }
        }
        for (index, name) in names.iter().enumerate() {
            if let Err(error) = fs::rename(&staged[index], self.dir.join(name)) {
                let mut rollback_errors = Vec::new();
                for (restored, old) in previous.iter().enumerate().take(index) {
                    let target = self.dir.join(names[restored]);
                    let result = match old {
                        Some(bytes) => stage_file(&target, bytes).and_then(|temp| {
                            fs::rename(&temp, &target).map_err(|error| {
                                let _ = fs::remove_file(temp);
                                error.to_string()
                            })
                        }),
                        None => fs::remove_file(&target).map_err(|error| error.to_string()),
                    };
                    if let Err(error) = result {
                        rollback_errors.push(error);
                    }
                }
                cleanup(&staged);
                let suffix = if rollback_errors.is_empty() {
                    String::new()
                } else {
                    format!("；恢复原配置失败：{}", rollback_errors.join("；"))
                };
                return Err(format!("无法保存配置 {name}：{error}{suffix}"));
            }
        }
        self.trusted_dirty = false;
        Ok(())
    }
}

fn read_background_file(path: &Path) -> Result<Vec<u8>, String> {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("背景图片已更改或不可用".into());
    }
    background::read(path)
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = stage_file(target, bytes)?;
    fs::rename(&temporary, target).map_err(|error| {
        let _ = fs::remove_file(temporary);
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        format!("无法保存配置 {name}：{error}")
    })
}

fn stage_file(target: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let temporary = target.with_file_name(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    result.map_err(|error: std::io::Error| {
        let _ = fs::remove_file(&temporary);
        format!("无法保存配置 {name}：{error}")
    })?;
    Ok(temporary)
}

fn cleanup(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

fn openssh_fingerprints(data: &str, profile: &Value) -> Vec<String> {
    let host = profile["host"].as_str().unwrap_or("");
    let target = if profile["port"] == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{}", profile["port"])
    };
    let mut found = Vec::new();
    for line in data.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', '@']) {
            continue;
        }
        let columns = line.split_whitespace().collect::<Vec<_>>();
        if columns.len() < 3 {
            continue;
        }
        let matches = columns[0].split(',').any(|host| {
            if host.starts_with("|1|") {
                let parts = host.split('|').collect::<Vec<_>>();
                if parts.len() != 4 {
                    return false;
                }
                let (Ok(salt), Ok(expected)) =
                    (STANDARD.decode(parts[2]), STANDARD.decode(parts[3]))
                else {
                    return false;
                };
                let Ok(mut hash) = Hmac::<Sha1>::new_from_slice(&salt) else {
                    return false;
                };
                hash.update(target.as_bytes());
                hash.verify_slice(&expected).is_ok()
            } else {
                host.eq_ignore_ascii_case(&target)
            }
        });
        if matches {
            let Ok(key) = STANDARD.decode(columns[2]) else {
                continue;
            };
            found.push(format!(
                "SHA256:{}",
                STANDARD_NO_PAD.encode(Sha256::digest(key))
            ));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::current_dir()
                .unwrap()
                .join("test-output")
                .join(format!("lion-rust-store-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn open(&self) -> Store {
            Store::open(self.0.clone()).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn profile() -> Value {
        json!({"id":"saved", "name":"Fixture", "host":"192.0.2.10", "username":"user", "authType":"password", "tunnels":[]})
    }

    #[test]
    fn sync_preserves_app_fields_and_detaches() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(dir.path().into()).unwrap();
        let p = dir.path().join("config");
        assert!(s.set_config(&json!("x\n")).is_err());
        s.set_config(&json!(p)).unwrap();
        let mut v = profile();
        v["id"] = json!("a");
        v["sshConfigAlias"] = json!("alias");
        v["syncWithSshConfig"] = json!(true);
        for delete in [true, false] {
            fs::write(&p, "Host alias\nHostName first\nProxyJump jump").unwrap();
            s.save(&v, None).unwrap();
            let a = s.sync_profile("a").unwrap().unwrap();
            assert_eq!(a["name"], v["name"]);
            fs::write(&p, "Host alias\nHostName second\nProxyJump jump").unwrap();
            let b = s.sync_profile("a").unwrap().unwrap();
            assert_eq!(a["jumpHosts"][0]["id"], b["jumpHosts"][0]["id"]);
            fs::write(&p, "Host alias\nProxyCommand nc").unwrap();
            assert!(s.sync_profile("a").is_err());
            if delete {
                fs::remove_file(&p).unwrap()
            } else {
                fs::write(&p, "Host other").unwrap()
            }
            s.sync_profile("a").unwrap();
            s = Store::open(dir.path().into()).unwrap();
            let saved = s.get("a").unwrap();
            assert!(saved["sshConfigAlias"].is_null());
            assert_eq!(saved["host"], "second");
        }
    }
    #[test]
    fn new_store_initializes_same_four_files_and_stays_empty() {
        let fixture = Fixture::new();
        assert!(fixture.open().public_profiles().is_empty());
        for name in FILES {
            assert!(fixture.0.join(name).is_file());
        }
        assert_eq!(
            fixture.open().settings,
            json!({"sshConfigPath":null,"theme":"system", "language":"system", "skin":"classic", "background":{"file":null,"opacity":30,"blur":45}})
        );
    }

    #[test]
    fn connected_servers_survive_reopen_and_are_removed_with_profiles() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.save(&profile(), None).unwrap();
        assert!(store.connected_profile_ids().is_empty());
        store.set_connection_state("saved", true).unwrap();
        store.set_connection_state("saved", true).unwrap();
        assert_eq!(fixture.open().connected_profile_ids(), vec!["saved"]);
        assert_eq!(store.settings["connectedProfileIds"], json!(["saved"]));
        store.set_connection_state("saved", false).unwrap();
        assert!(fixture.open().connected_profile_ids().is_empty());
        store.set_connection_state("saved", true).unwrap();
        store.remove("saved").unwrap();
        assert!(fixture.open().connected_profile_ids().is_empty());
        assert_eq!(fixture.open().settings["connectedProfileIds"], json!([]));
        assert!(store.set_connection_state("missing", true).is_err());
    }

    #[test]
    fn appearance_migrates_without_losing_top_level_or_nested_extensions() {
        let fixture = Fixture::new();
        fixture.open();
        fs::write(
            fixture.0.join(FILES[3]),
            r#"{"theme":"dark","skin":"unknown","future":true,"background":{"file":"../outside.png","opacity":"bad","future":{"value":42}}}"#,
        ).unwrap();
        let mut store = fixture.open();
        assert_eq!(store.appearance()["skin"], "classic");
        assert_eq!(
            store.appearance()["background"],
            json!({"file":null,"opacity":30,"blur":45,"revision":0})
        );
        assert!(store.set_skin("unknown").is_err());
        store.set_skin("slate").unwrap();
        store.set_background_opacity(125).unwrap();
        store.set_background_blur(150).unwrap();
        let reopened = fixture.open();
        assert_eq!(
            reopened.settings,
            json!({
                "sshConfigPath":null,"theme":"dark", "language":"system", "skin":"slate", "future":true,
                "background":{"file":null,"opacity":100,"blur":100,"future":{"value":42}}
            })
        );
        store.set_background_opacity(-1).unwrap();
        assert_eq!(fixture.open().settings["background"]["opacity"], 0);
        store.set_background_blur(-5).unwrap();
        assert_eq!(fixture.open().settings["background"]["blur"], 0);
    }

    fn stage_fixture(store: &mut Store, extension: &str, bytes: &[u8]) -> (uuid::Uuid, String) {
        let staged = store.stage_background(extension, bytes).unwrap();
        (
            uuid::Uuid::parse_str(staged["token"].as_str().unwrap()).unwrap(),
            staged["file"].as_str().unwrap().to_owned(),
        )
    }

    #[test]
    fn background_replacement_and_clear_keep_the_managed_file_and_settings_consistent() {
        let png = background::tests::png_fixture();
        let gif = background::tests::gif_fixture();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.set_background_opacity(43).unwrap();
        let (first, first_file) = stage_fixture(&mut store, "png", &png);
        assert!(store.appearance()["background"]["file"].is_null());
        assert!(!fixture.0.join(&first_file).exists());
        assert_eq!(store.staged_background_bytes(first).unwrap(), png);
        store.commit_background(first).unwrap();
        assert_eq!(fixture.open().background_bytes(0).unwrap(), png);

        let (next, next_file) = stage_fixture(&mut store, "png", &png);
        assert_ne!(first_file, next_file);
        assert_eq!(store.background_bytes(1).unwrap(), png);
        assert!(fixture.0.join(&first_file).is_file());
        store.commit_background(next).unwrap();
        assert!(!fixture.0.join(&first_file).exists());
        assert!(store.background_bytes(1).is_err());
        assert_eq!(store.background_bytes(2).unwrap(), png);

        let (cross_format, gif_file) = stage_fixture(&mut store, "gif", &gif);
        store.commit_background(cross_format).unwrap();
        assert!(!fixture.0.join(&next_file).exists());
        assert_eq!(fixture.open().background_bytes(0).unwrap(), gif);
        assert_eq!(store.appearance()["background"]["opacity"], 43);

        let (candidate, failed_file) = stage_fixture(&mut store, "png", &png);
        let settings = fixture.0.join(FILES[3]);
        let saved = fs::read(&settings).unwrap();
        fs::remove_file(&settings).unwrap();
        fs::create_dir(&settings).unwrap();
        assert!(store.commit_background(candidate).is_err());
        assert!(!fixture.0.join(&failed_file).exists());
        assert!(store.clear_background().is_err());
        assert_eq!(store.background_bytes(3).unwrap(), gif);
        fs::remove_dir(&settings).unwrap();
        fs::write(&settings, saved).unwrap();
        store.clear_background().unwrap();
        assert!(!fixture.0.join(&gif_file).exists());
        assert_eq!(
            fixture.open().appearance()["background"],
            json!({"file":null,"opacity":43,"blur":45,"revision":0})
        );
    }

    #[test]
    fn damaged_same_and_cross_format_backgrounds_leave_current_image_intact() {
        let png = background::tests::png_fixture();
        let gif = background::tests::gif_fixture();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let (active, file) = stage_fixture(&mut store, "png", &png);
        store.commit_background(active).unwrap();
        let path = fixture.0.join(file);
        let settings = fs::read(fixture.0.join(FILES[3])).unwrap();
        for (extension, bytes) in [("png", &png), ("gif", &gif)] {
            assert!(store
                .stage_background(extension, &bytes[..bytes.len() - 1])
                .is_err());
            assert_eq!(fs::read(&path).unwrap(), png);
            assert_eq!(fs::read(fixture.0.join(FILES[3])).unwrap(), settings);
        }
        let (staged, unused) = stage_fixture(&mut store, "gif", &gif);
        store.discard_background(staged);
        assert!(store.commit_background(staged).is_err());
        assert!(!fixture.0.join(unused).exists());
        assert_eq!(fs::read(&path).unwrap(), png);
        assert_eq!(fs::read(fixture.0.join(FILES[3])).unwrap(), settings);
    }

    #[test]
    fn altered_staged_background_cannot_commit_after_renderer_read() {
        let png = background::tests::png_fixture();
        let gif = background::tests::gif_fixture();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let (active, _) = stage_fixture(&mut store, "png", &png);
        store.commit_background(active).unwrap();
        let settings = fs::read(fixture.0.join(FILES[3])).unwrap();
        let (pending, unused) = stage_fixture(&mut store, "gif", &gif);
        assert_eq!(store.staged_background_bytes(pending).unwrap(), gif);
        fs::write(&store.staged(pending).unwrap().path, &gif[..gif.len() - 1]).unwrap();
        assert!(store.commit_background(pending).is_err());
        store.discard_background(pending);
        assert!(!fixture.0.join(unused).exists());
        assert_eq!(store.background_bytes(1).unwrap(), png);
        assert_eq!(fs::read(fixture.0.join(FILES[3])).unwrap(), settings);
    }

    #[test]
    fn startup_prunes_only_unreferenced_managed_background_files() {
        let png = background::tests::png_fixture();
        let fixture = Fixture::new();
        let mut store = fixture.open();
        fs::write(fixture.0.join("background.png"), &png).unwrap();
        store.settings["background"]["file"] = json!("background.png");
        store.persist().unwrap();
        let (token, unreferenced) = stage_fixture(&mut store, "png", &png);
        let stage_path = store.staged(token).unwrap().path.clone();
        let files = [
            "background.jpg".to_owned(),
            unreferenced.clone(),
            format!("{unreferenced}.tmp"),
        ];
        for name in &files {
            fs::write(fixture.0.join(name), &png).unwrap();
        }
        for name in [
            "background-holiday.png",
            "background.png.backup",
            "background-not-a-uuid.png.tmp",
        ] {
            fs::write(fixture.0.join(name), &png).unwrap();
        }
        let reopened = fixture.open();
        assert_eq!(reopened.background_bytes(0).unwrap(), png);
        for name in files {
            assert!(!fixture.0.join(name).exists());
        }
        assert!(!stage_path.exists());
        for name in [
            "background-holiday.png",
            "background.png.backup",
            "background-not-a-uuid.png.tmp",
        ] {
            assert!(fixture.0.join(name).exists());
        }
    }

    #[test]
    fn stale_or_malformed_remembered_connections_do_not_select_other_profiles() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.save(&profile(), None).unwrap();
        store.settings["connectedProfileIds"] = json!(["missing", 42, "saved", "saved"]);
        store.persist().unwrap();
        assert_eq!(fixture.open().connected_profile_ids(), vec!["saved"]);
        for invalid in [Value::Null, json!(true), json!("saved"), json!({})] {
            store.settings["connectedProfileIds"] = invalid;
            store.persist().unwrap();
            assert!(fixture.open().connected_profile_ids().is_empty());
        }
    }

    #[test]
    fn language_preference_is_persisted_and_invalid_values_migrate_without_losing_extensions() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        for preference in ["en", "zh", "system"] {
            store.set_language(preference).unwrap();
            assert_eq!(fixture.open().settings["language"], preference);
        }
        assert!(store.set_language("fr").is_err());
        assert_eq!(fixture.open().settings["language"], "system");
        for invalid in [json!("de"), json!(true), json!({}), Value::Null] {
            fs::write(
                fixture.0.join(FILES[3]),
                json!({"language":invalid,"future":"retained"}).to_string(),
            )
            .unwrap();
            let mut migrated = fixture.open();
            assert_eq!(migrated.settings["language"], "system");
            assert_eq!(migrated.settings["future"], "retained");
            migrated.set_language("en").unwrap();
            assert_eq!(fixture.open().settings["future"], "retained");
        }
    }

    #[test]
    fn existing_files_are_not_rewritten_and_unknown_fields_survive_updates() {
        let fixture = Fixture::new();
        let mut saved = profile();
        saved["extension"] = json!({"future":true});
        saved["gpu"] = json!({"newThreshold":12});
        saved["tunnels"] = json!([{"id":"tunnel", "direction":"remote", "future": "retained"}]);
        let bytes = json!([saved]).to_string();
        fs::write(fixture.0.join(FILES[0]), &bytes).unwrap();
        fs::write(
            fixture.0.join(FILES[1]),
            r#"{"saved":"opaque-legacy-value"}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join(FILES[3]),
            r#"{"theme":"dark","future":"retained"}"#,
        )
        .unwrap();
        let mut store = fixture.open();
        assert_eq!(fs::read_to_string(fixture.0.join(FILES[0])).unwrap(), bytes);
        assert_eq!(store.public_profiles()[0]["hasSavedSecret"], true);
        assert!(store.public_profiles()[0].get("extension").is_none());
        store.set_theme("light").unwrap();
        let saved: Value =
            serde_json::from_slice(&fs::read(fixture.0.join(FILES[0])).unwrap()).unwrap();
        assert_eq!(saved[0]["extension"], json!({"future":true}));
        assert_eq!(saved[0]["gpu"]["newThreshold"], 12);
        assert_eq!(saved[0]["tunnels"][0]["future"], "retained");
        assert_eq!(fixture.open().settings["future"], "retained");
        assert_eq!(fixture.open().secrets["saved"], "opaque-legacy-value");
    }

    #[test]
    fn corrupted_config_fails_without_replacing_it() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join(FILES[0]), "{broken").unwrap();
        assert!(Store::open(fixture.0.clone())
            .err()
            .unwrap()
            .contains("无法读取配置 profiles.json"));
        assert_eq!(
            fs::read_to_string(fixture.0.join(FILES[0])).unwrap(),
            "{broken"
        );
        assert!(!fixture.0.join(FILES[1]).exists());
    }

    #[test]
    fn write_failure_rolls_back_memory_and_does_not_truncate_other_files() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.save(&profile(), None).unwrap();
        store.set_connection_state("saved", true).unwrap();
        let previous = fs::read(fixture.0.join(FILES[0])).unwrap();
        fs::remove_file(fixture.0.join(FILES[3])).unwrap();
        fs::create_dir(fixture.0.join(FILES[3])).unwrap();
        assert!(store.remove("saved").is_err());
        assert_eq!(store.get("saved").unwrap()["host"], "192.0.2.10");
        assert_eq!(store.connected_profile_ids(), vec!["saved"]);
        assert!(store.set_connection_state("saved", false).is_err());
        assert_eq!(store.connected_profile_ids(), vec!["saved"]);
        assert!(store.set_theme("light").is_err());
        assert_eq!(store.settings["theme"], "system");
        assert!(store.set_language("en").is_err());
        assert_eq!(store.settings["language"], "system");
        let mut updated = profile();
        updated["host"] = json!("192.0.2.11");
        assert!(store.save(&updated, None).is_err());
        assert_eq!(store.get("saved").unwrap()["host"], "192.0.2.10");
        assert_eq!(fs::read(fixture.0.join(FILES[0])).unwrap(), previous);
        assert!(fs::read_dir(&fixture.0).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
    }

    #[test]
    fn legacy_or_invalid_secrets_are_never_treated_as_plaintext() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        store
            .secrets
            .insert("saved".into(), json!("legacy-encrypted-value"));
        assert!(store
            .read_secret("saved")
            .unwrap_err()
            .contains("重新输入密码或密钥口令"));
        assert_eq!(store.secrets["saved"], "legacy-encrypted-value");
        store
            .secrets
            .insert("saved".into(), json!("native:v1:not-base64!"));
        assert!(store.read_secret("saved").is_err());
        assert_eq!(store.read_secret("missing").unwrap(), json!({}));
    }

    #[cfg(windows)]
    #[test]
    fn auto_secrets_survive_reordering_and_sync() {
        let fixture = Fixture::new();
        let mut s = fixture.open();
        let f = fixture.0.join("config");
        fs::write(&f, "Host alias\nProxyJump a,b").unwrap();
        s.set_config(&json!(f)).unwrap();
        let mut v = profile();
        v["sshConfigAlias"] = json!("alias");
        v["syncWithSshConfig"] = json!(true);
        let p = s.synced(&v).unwrap();
        let id = p["jumpHosts"][0]["id"].as_str().unwrap();
        s.save(&p,Some(&json!({"remember":true,"password":"fallback","passphrase":"unlock","jumpHosts":{id:{"passphrase":"hop","remember":true}}}))).unwrap();
        fs::write(&f, "Host alias\nProxyJump b,a").unwrap();
        let fresh = s.sync_profile("saved").unwrap().unwrap();
        assert_eq!(fresh["jumpHosts"][1]["id"], id);
        let saved = fixture.open().read_secret("saved").unwrap();
        assert_eq!(saved["password"], "fallback");
        assert_eq!(saved["passphrase"], "unlock");
        assert_eq!(saved["jumpHosts"][id]["passphrase"], "hop");
    }
    #[cfg(windows)]
    #[test]
    fn existing_dpapi_format_round_trips_without_plaintext_on_disk() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let value = "fixture-password-秘密";
        store
            .save(
                &profile(),
                Some(&json!({"password":value, "remember":true})),
            )
            .unwrap();
        assert!(store.secrets["saved"]
            .as_str()
            .unwrap()
            .starts_with(SECRET_PREFIX));
        assert!(!fs::read_to_string(fixture.0.join(FILES[1]))
            .unwrap()
            .contains(value));
        assert_eq!(
            fixture.open().read_secret("saved").unwrap(),
            json!({"password":value})
        );
        store
            .save(&profile(), Some(&json!({"password":"", "remember":true})))
            .unwrap();
        assert_eq!(
            store.read_secret("saved").unwrap(),
            json!({"password":value})
        );
        store
            .save(&profile(), Some(&json!({"remember":false})))
            .unwrap();
        assert_eq!(fixture.open().read_secret("saved").unwrap(), json!({}));
    }

    #[test]
    fn openssh_plain_and_hashed_hosts_use_same_sha256_fingerprint() {
        let key = STANDARD.encode(b"fixture-public-key");
        let expected = format!(
            "SHA256:{}",
            STANDARD_NO_PAD.encode(Sha256::digest(b"fixture-public-key"))
        );
        let mut host = model::normalize_profile(&profile()).unwrap();
        let mut mac = Hmac::<Sha1>::new_from_slice(b"fixture-salt").unwrap();
        mac.update(b"[192.0.2.10]:2222");
        // OpenSSH hashed hostname format has no trailing delimiter.
        let hashed = format!(
            "|1|{}|{}",
            STANDARD.encode(b"fixture-salt"),
            STANDARD.encode(mac.finalize().into_bytes())
        );
        let data = format!("# comment\n192.0.2.10,example.test ssh-ed25519 {key}\n{hashed} ssh-rsa {key}\n@revoked 192.0.2.10 ssh-rsa {key}\n");
        assert_eq!(openssh_fingerprints(&data, &host), vec![expected.clone()]);
        host["port"] = json!(2222);
        assert_eq!(openssh_fingerprints(&data, &host), vec![expected]);
    }

    #[test]
    fn disabled_trust_never_opens_or_rewrites_pin_file() {
        let fixture = Fixture::new();
        drop(fixture.open());
        let f = fixture.0.join(FILES[2]);
        fs::write(&f, b"invalid json").unwrap();
        let before = f.metadata().unwrap().modified().unwrap();
        let mut s = fixture.open();
        let mut p = profile();
        p["userKnownHostsFile"] = json!("NUL");
        s.save(&p, None).unwrap();
        s.set_connection_state("saved", true).unwrap();
        assert!(s.fingerprints(&p).unwrap().is_empty());
        s.trust(&p, "pin").unwrap();
        assert_eq!(before, f.metadata().unwrap().modified().unwrap());
        assert_eq!(fs::read(&f).unwrap(), b"invalid json");
    }

    #[test]
    fn first_open_without_profiles_does_not_read_or_overwrite_malformed_known_hosts() {
        let fixture = Fixture::new();
        let known = fixture.0.join(FILES[2]);
        fs::write(&known, b"{malformed known hosts").unwrap();
        assert!(!fixture.0.join(FILES[0]).exists());
        let before = known.metadata().unwrap().modified().unwrap();
        let mut store = fixture.open();
        assert!(fixture.0.join(FILES[0]).is_file());
        assert_eq!(fs::read(&known).unwrap(), b"{malformed known hosts");
        let mut p = profile();
        p["userKnownHostsFile"] = json!("NUL");
        store.save(&p, None).unwrap();
        assert!(store.fingerprints(&p).unwrap().is_empty());
        store.trust(&p, "SHA256:ignored").unwrap();
        assert_eq!(before, known.metadata().unwrap().modified().unwrap());
        assert_eq!(fs::read(&known).unwrap(), b"{malformed known hosts");
        // Non-NUL profiles lazily load known-hosts.json and report the malformed file.
        let non_nul = model::normalize_profile(&profile()).unwrap();
        assert!(store.fingerprints(&non_nul).is_err());
        assert!(store.trust(&non_nul, "SHA256:pin").is_err());
    }
    #[test]
    fn unreadable_is_not_empty() {
        let fixture = Fixture::new();
        let s = fixture.open();
        let f = fixture.0.join("hosts");
        let mut p = model::normalize_profile(&profile()).unwrap();
        p["userKnownHostsFile"] = json!(f);
        assert!(s.fingerprints(&p).unwrap().is_empty());
        fs::write(&f, [255]).unwrap();
        assert!(s.fingerprints(&p).is_err());
        fs::write(&f, "192.0.2.10 ssh-ed25519 Zm9v").unwrap();
        let known = s.fingerprints(&p).unwrap();
        fs::write(&f, "192.0.2.10 ssh-ed25519 YmFy").unwrap();
        assert_ne!(s.fingerprints(&p).unwrap(), known);
    }
    #[test]
    fn custom_and_disabled_known_hosts() {
        let fixture = Fixture::new();
        let mut s = fixture.open();
        let mut p = model::normalize_profile(&profile()).unwrap();
        let path = fixture.0.join("custom_hosts");
        fs::write(&path, "192.0.2.10 ssh-ed25519 Zm9v").unwrap();
        p["userKnownHostsFile"] = json!(path);
        assert_eq!(s.fingerprints(&p).unwrap().len(), 1);
        for disabled in ["NUL", "nul", "/dev/null", "None"] {
            p["userKnownHostsFile"] = json!(disabled);
            s.trust(&p, "bad").unwrap();
            assert!(s.fingerprints(&p).unwrap().is_empty());
        }
        assert!(s.trusted.is_empty());
        assert!(s.set_config(&json!("😀".repeat(1025))).is_err());
        s.set_config(&json!(" ")).unwrap();
        assert!(s.settings["sshConfigPath"].is_null());
    }
    #[test]
    fn trusted_endpoint_array_is_persisted_in_existing_format() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let profile = model::normalize_profile(&profile()).unwrap();
        store.trust(&profile, "SHA256:fixture").unwrap();
        assert_eq!(
            fixture.open().fingerprints(&profile).unwrap(),
            vec!["SHA256:fixture"]
        );
        let data: Value =
            serde_json::from_slice(&fs::read(fixture.0.join(FILES[2])).unwrap()).unwrap();
        assert_eq!(data, json!({"192.0.2.10:22":["SHA256:fixture"]}));
    }

    #[test]
    fn reordering_profiles_persists_order_and_preserves_fields_and_secrets() {
        let fixture = Fixture::new();
        let mut p1 = profile();
        p1["id"] = json!("p1");
        p1["name"] = json!("Server 1");
        p1["extension"] = json!({"future": "kept"});
        let mut p2 = profile();
        p2["id"] = json!("p2");
        p2["name"] = json!("Server 2");
        let mut p3 = profile();
        p3["id"] = json!("p3");
        p3["name"] = json!("Server 3");
        fs::write(fixture.0.join(FILES[0]), json!([p1, p2, p3]).to_string()).unwrap();
        fs::write(fixture.0.join(FILES[1]), r#"{"p1":"native:v1:secret"}"#).unwrap();

        let mut store = fixture.open();
        let reordered = store
            .reorder(&["p3".into(), "p1".into(), "p2".into()])
            .unwrap();
        let returned_ids: Vec<&str> = reordered
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(returned_ids, vec!["p3", "p1", "p2"]);
        assert_eq!(reordered[1]["hasSavedSecret"], true);

        let reopened = fixture.open();
        let persisted_ids: Vec<String> = reopened
            .public_profiles()
            .into_iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(persisted_ids, vec!["p3", "p1", "p2"]);
        let raw: Value =
            serde_json::from_slice(&fs::read(fixture.0.join(FILES[0])).unwrap()).unwrap();
        assert_eq!(raw[1]["extension"], json!({"future": "kept"}));
        assert_eq!(reopened.secrets["p1"], "native:v1:secret");
    }

    #[test]
    fn reordering_with_missing_duplicate_or_unknown_ids_preserves_all_profiles() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        for id in ["p1", "p2", "p3"] {
            let mut item = profile();
            item["id"] = json!(id);
            item["name"] = json!(id);
            store.save(&item, None).unwrap();
        }
        let reordered = store
            .reorder(&["p3".into(), "unknown".into(), "p3".into()])
            .unwrap();
        let ids: Vec<String> = reordered
            .into_iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, vec!["p3", "p1", "p2"]);
        let persisted_ids: Vec<String> = fixture
            .open()
            .public_profiles()
            .into_iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(persisted_ids, vec!["p3", "p1", "p2"]);
    }
}
