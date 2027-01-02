//! A settings preview authorizes only the routes and sessions displayed to
//! the user. Rebuild the plan when applying, then commit those exact values.
use super::{matching_secrets, same_connection, Reply, Service, Store};
use crate::ssh_config::{self, Config};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;
use uuid::Uuid;

const STALE: &str = "SSH 配置或连接已变化，请重新应用并确认";

struct Update {
    old: Value,
    next: Value,
    retire: Option<Uuid>,
}

impl Update {
    fn id(&self) -> &str {
        self.old["id"].as_str().unwrap()
    }

    fn signature(&self) -> Value {
        // Newly discovered jump hosts receive random local IDs on each parse.
        // Compare their ordered login details instead of those generated IDs.
        let mut next = self.next.clone();
        if let Some(hops) = next["jumpHosts"].as_array_mut() {
            for hop in hops {
                hop.as_object_mut().unwrap().remove("id");
            }
        }
        json!([self.old, next, self.retire.map(|id| id.to_string())])
    }
}

fn sync_ids(store: &Store) -> Vec<String> {
    let mut ids: Vec<_> = store
        .profiles
        .iter()
        .filter(|profile| profile["syncWithSshConfig"] == true)
        .map(|profile| profile["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

impl Service {
    fn sync_update(&self, old: Value, next: Value, worker: bool) -> Update {
        let retire = if !worker && !same_connection(&old, &next) {
            self.devices
                .lock()
                .unwrap()
                .get(old["id"].as_str().unwrap())
                .map(|device| device.session_id)
        } else {
            None
        };
        Update { old, next, retire }
    }

    fn commit_sync(
        &self,
        store: &mut Store,
        path: Option<&Value>,
        updates: &[Update],
    ) -> Result<Vec<Value>, String> {
        let changes: Vec<_> = updates
            .iter()
            .map(|u| (&u.next, u.retire.is_some()))
            .collect();
        store.commit_ssh_sync(path, &changes)?;
        // This still holds the store lock used by authentication. A late
        // success cannot restore a retired endpoint or its old credentials.
        for update in updates {
            if update.retire.is_some() {
                if let Some(device) = self.devices.lock().unwrap().get(update.id()) {
                    device.desired.store(false, Ordering::SeqCst);
                }
            }
            if !same_connection(&update.old, &update.next) {
                if let Some(cached) = self.secrets.lock().unwrap().get_mut(update.id()) {
                    *cached = matching_secrets(&update.old, &update.next, cached);
                }
            }
        }
        Ok(updates
            .iter()
            .map(|u| store.public_profiles_for(Some(u.id())).pop().unwrap())
            .collect())
    }

    async fn finish_sync(
        &self,
        update: &Update,
        public: Value,
        worker: bool,
    ) -> Result<(), String> {
        let id = update.id();
        if update.retire.is_some() {
            self.disconnect(id).await?;
        }
        if !worker && !same_connection(&update.old, &update.next) {
            self.update_disconnected_profile(&update.next, true);
        }
        if update.next["syncWithSshConfig"] != true {
            self.event(
                id,
                "info",
                "SSH 配置文件或别名已移除，已保留连接参数并停止同步",
            );
        }
        (self.sink)("lion:profile-updated", public);
        Ok(())
    }

    pub(super) async fn sync_from(&self, id: &str, worker: bool, batch: Option<&Config>) -> Reply {
        let mut guard = self.store.lock().await;
        let store = guard.as_mut().unwrap();
        let old = store.get(id)?;
        let next = store.synced_from(&old, batch)?;
        if next == old {
            return Ok(old);
        }
        let update = self.sync_update(old, next, worker);
        let public = self
            .commit_sync(store, None, std::slice::from_ref(&update))?
            .pop()
            .unwrap();
        drop(guard);
        self.finish_sync(&update, public, worker).await?;
        Ok(update.next)
    }

    pub(super) async fn configure_ssh(&self, args: &[Value], preview: bool) -> Reply {
        let (path, approval) = match args {
            [path] => (Store::config_path(path)?, None),
            [path, Value::String(token)] if !preview => (Store::config_path(path)?, Some(token)),
            _ => return Err("SSH 配置路径格式不正确".into()),
        };
        let _sync = self.startup_restored.lock().await;
        // Connect, reconnect and profile edits use the same operation locks.
        // Take them in ID order without holding the store across an await.
        let ids = sync_ids(self.store.lock().await.as_ref().unwrap());
        let mut operations = vec![];
        if !preview {
            for id in &ids {
                operations.push(self.operation_lock(id).lock_owned().await);
            }
        }
        let settings = json!({"sshConfigPath":path});
        let file = ssh_config::path(&settings);
        let config = if path.is_null() {
            Config::load(&file)?
        } else {
            Config::load_required(&file)?
        };
        let mut guard = self.store.lock().await;
        let store = guard.as_mut().unwrap();
        if ids != sync_ids(store) {
            return Err(STALE.into());
        }
        let mut updates = vec![];
        let mut devices = vec![];
        let mut unlinked = vec![];
        for id in ids {
            let old = store.get(&id)?;
            let next = store.synced_from(&old, Some(&config))?;
            if old == next {
                continue;
            }
            let update = self.sync_update(old, next, false);
            if update.retire.is_some() {
                devices.push(update.old["name"].clone());
            }
            if update.next["syncWithSshConfig"] != true {
                unlinked.push(update.old["name"].clone());
            }
            updates.push(update);
        }
        let signature = json!([
            path,
            updates.iter().map(Update::signature).collect::<Vec<_>>()
        ]);
        let token = format!("{:x}", Sha256::digest(signature.to_string()));
        if preview {
            return Ok(json!({"devices":devices, "unlinked":unlinked, "token":token}));
        }
        if approval.map_or(!devices.is_empty() || !unlinked.is_empty(), |given| {
            given != &token
        }) {
            return Err(STALE.into());
        }
        if self.quitting.load(Ordering::SeqCst) {
            return Err("应用正在关闭".into());
        }
        let public = self.commit_sync(store, Some(&path), &updates)?;
        drop(guard);
        for (update, profile) in updates.iter().zip(public) {
            self.finish_sync(update, profile, false).await?;
        }
        Ok(ssh_config::settings_from(&settings, &Ok(config)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Arc};

    #[tokio::test]
    async fn sync_rejects_bad_paths_and_requires_confirmation_before_unlinking() {
        let temp = tempfile::tempdir().unwrap();
        let service = Service::open(temp.path().into(), "light", Arc::new(|_, _| {}));
        let original = temp.path().join("original");
        let candidate = temp.path().join("candidate");
        let apply = "set-ssh-config-path";
        let preview = "preview-ssh-config-path";
        fs::write(&original, "Host x\n HostName first\n User test").unwrap();
        service.request(apply, vec![json!(original)]).await.unwrap();
        let mut draft = service
            .request("list-ssh-config-hosts", vec![])
            .await
            .unwrap()[0]["draft"]
            .clone();
        draft["id"] = json!("target");
        service.request("save-profile", vec![draft]).await.unwrap();
        for method in [preview, apply] {
            for bad in [
                json!(candidate),
                json!(temp.path()),
                json!("bad\n"),
                json!(1),
            ] {
                assert!(service.request(method, vec![bad]).await.is_err());
            }
        }
        fs::write(
            &candidate,
            "Host x\n HostName second\n User test\n ProxyJump gateway",
        )
        .unwrap();
        let checked = service
            .request(preview, vec![json!(candidate)])
            .await
            .unwrap();
        assert_eq!(checked["devices"], json!([]));
        assert_eq!(checked["unlinked"], json!([]));
        // A new ProxyJump receives a different random hop ID on each parse.
        service
            .request(apply, vec![json!(candidate), checked["token"].clone()])
            .await
            .unwrap();
        assert_eq!(
            service.profile("target").await.unwrap()["jumpHosts"][0]["host"],
            "gateway"
        );
        fs::write(&original, "Host another\n HostName other").unwrap();
        let checked = service
            .request(preview, vec![json!(original)])
            .await
            .unwrap();
        assert_eq!(checked["unlinked"], json!(["x"]));
        assert!(service.request(apply, vec![json!(original)]).await.is_err());
        assert_eq!(
            service
                .request("get-ssh-config-settings", vec![])
                .await
                .unwrap()["path"],
            json!(candidate)
        );
        assert_eq!(
            service.profile("target").await.unwrap()["syncWithSshConfig"],
            true
        );
        service
            .request(apply, vec![json!(original), checked["token"].clone()])
            .await
            .unwrap();
        let detached = service.profile("target").await.unwrap();
        assert_eq!(detached["host"], "second");
        assert_eq!(detached["syncWithSshConfig"], false);
    }
}
