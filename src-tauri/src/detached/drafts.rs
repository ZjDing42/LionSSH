//! A review freezes live file editors without closing them. Closed windows may
//! also own unsaved tabs in the handoff store. Only the main window can review.
use super::*;

const REVIEW_ERROR: &str = "无法确认独立窗口中的编辑内容，操作已取消";

#[derive(Clone)]
pub(super) struct Review {
    profile: Option<String>,
}

impl Review {
    pub(super) fn includes(&self, key: &DetachedKey) -> bool {
        key.kind == DetachedKind::Files
            && self.profile.as_ref().is_none_or(|id| id == &key.profile_id)
    }
}

fn unsaved(tab: &Value) -> bool {
    tab["kind"] == "text"
        && tab["clean"] != true
        && tab["reload"] != true
        && tab["text"].is_string()
        && tab["text"] != tab["saved"]
}

impl DetachedManager {
    pub(super) fn reviewing(&self, key: &DetachedKey) -> bool {
        self.draft_review
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.includes(key))
    }

    fn draft_paths(&self, review: &Review) -> Vec<(DetachedKey, String)> {
        let snapshots = self.snapshots.lock().unwrap();
        let mut result = Vec::new();
        for (key, entry) in snapshots.iter().filter(|(key, _)| review.includes(key)) {
            if let Some(tabs) = entry.snapshot["tabs"].as_array() {
                for tab in tabs.iter().filter(|tab| unsaved(tab)) {
                    if let Some(path) = tab["path"].as_str() {
                        result.push((key.clone(), path.to_owned()));
                    }
                }
            }
        }
        result.sort_by(|a, b| (&a.0.profile_id, &a.1).cmp(&(&b.0.profile_id, &b.1)));
        result
    }

    // A closed window no longer has a renderer. Save each dirty tab through the
    // same SFTP revision checks as Ctrl+S, retaining successful saves on retry.
    async fn save_closed(
        &self,
        service: &Arc<Service>,
        key: &DetachedKey,
        path: &str,
    ) -> Result<(), String> {
        let (revision, args) = {
            let snapshots = self.snapshots.lock().unwrap();
            let entry = snapshots.get(key).ok_or(REVIEW_ERROR)?;
            let tab = entry.snapshot["tabs"]
                .as_array()
                .and_then(|tabs| tabs.iter().find(|t| t["path"] == path && unsaved(t)))
                .ok_or(REVIEW_ERROR)?;
            (
                entry.revision,
                json!({
                    "profileId":key.profile_id, "path":path, "text":tab["text"],
                    "encoding":tab["encoding"], "revision":tab["revision"]
                }),
            )
        };
        let saved = service
            .files
            .request(service, "save", &args)
            .await
            .map_err(|error| format!("{path} — {error}"))?;
        let mut snapshots = self.snapshots.lock().unwrap();
        let entry = snapshots
            .get_mut(key)
            .filter(|s| s.revision == revision)
            .ok_or(REVIEW_ERROR)?;
        let tab = entry.snapshot["tabs"]
            .as_array_mut()
            .and_then(|tabs| tabs.iter_mut().find(|t| t["path"] == path))
            .ok_or(REVIEW_ERROR)?;
        tab["revision"] = saved["revision"].clone();
        tab["size"] = saved["size"].clone();
        tab["clean"] = json!(true);
        tab.as_object_mut().unwrap().remove("saved");
        entry.revision = self.next_snapshot_rev.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(())
    }

    pub async fn review_drafts(
        &self,
        app: &AppHandle,
        service: &Arc<Service>,
        action: &str,
        profile: Option<&str>,
    ) -> Result<Value, String> {
        let _op = self.op_lock.lock().await;
        if action == "release" {
            if let Some(review) = self.draft_review.lock().unwrap().take() {
                for entry in self.list().into_iter().filter(|e| {
                    e.kind == DetachedKind::Files
                        && review.profile.as_ref().is_none_or(|id| id == &e.profile_id)
                }) {
                    let _ = app.emit_to(
                        EventTarget::webview_window(&entry.label),
                        "lion:draft-review",
                        json!({"action":"release"}),
                    );
                }
            }
            return Ok(json!([]));
        }
        let review = Review {
            profile: profile.map(str::to_owned),
        };
        {
            let mut current = self.draft_review.lock().unwrap();
            match action {
                "check" if current.is_none() => *current = Some(review.clone()),
                "save"
                    if current
                        .as_ref()
                        .is_some_and(|r| r.profile == review.profile) => {}
                _ => return Err(REVIEW_ERROR.into()),
            }
        }
        let live: Vec<_> = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| review.includes(key))
            .map(|(key, label)| (key.clone(), label.clone()))
            .collect();
        for (_, label) in &live {
            let token = uuid::Uuid::new_v4().to_string();
            let (tx, rx) = oneshot::channel();
            self.pending_flushes.lock().unwrap().insert(
                token.clone(),
                PendingFlush {
                    label: label.clone(),
                    tx,
                },
            );
            let emitted = app
                .emit_to(
                    EventTarget::webview_window(label),
                    "lion:draft-review",
                    json!({"action":action, "token":token}),
                )
                .is_ok();
            let timeout = if action == "save" {
                Duration::from_secs(120)
            } else {
                FLUSH_TIMEOUT
            };
            let confirmed = flush_confirmed(emitted, rx, timeout).await;
            self.pending_flushes.lock().unwrap().remove(&token);
            if !confirmed {
                return Err(REVIEW_ERROR.into());
            }
        }
        let mut errors = HashMap::new();
        if action == "save" {
            {
                let snapshots = self.snapshots.lock().unwrap();
                for (key, _) in &live {
                    if let Some(error) = snapshots
                        .get(key)
                        .and_then(|s| s.snapshot["saveError"].as_str())
                    {
                        errors.insert(key.clone(), error.to_owned());
                    }
                }
            }
            for (key, path) in self.draft_paths(&review) {
                if !errors.contains_key(&key) && !live.iter().any(|(open, _)| open == &key) {
                    if let Err(error) = self.save_closed(service, &key, &path).await {
                        errors.insert(key, error);
                    }
                }
            }
        }
        let drafts = self.draft_paths(&review).into_iter().map(|(key,path)| {
            json!({"profileId":key.profile_id,"path":path,"saving":false,"detached":true,"error":errors.get(&key)})
        }).collect::<Vec<_>>();
        Ok(Value::Array(drafts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_only_includes_dirty_text_in_the_requested_scope() {
        let manager = DetachedManager::new();
        let data = json!({"tabs":[
            {"kind":"text","path":"/empty","text":"","saved":"x"},
            {"kind":"text","path":"/new","text":"new","saved":""},
            {"kind":"text","path":"/unchanged","text":"x","saved":"x"},
            {"kind":"text","path":"/compact","text":"x","clean":true},
            {"kind":"text","path":"/big","reload":true},
            {"kind":"image","path":"/img","text":"x"}
        ]});
        for profile in ["a", "b"] {
            for kind in [DetachedKind::Files, DetachedKind::Terminal] {
                let key = DetachedKey {
                    profile_id: profile.into(),
                    kind,
                };
                manager.put_snapshot(&key, data.clone()).unwrap();
            }
        }
        let all = Review { profile: None };
        assert_eq!(manager.draft_paths(&all).len(), 4);
        let one = Review {
            profile: Some("a".into()),
        };
        let paths = manager.draft_paths(&one);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].1, "/empty");
        assert_eq!(paths[1].1, "/new");
        assert!(paths
            .iter()
            .all(|(key, _)| key.profile_id == "a" && key.kind == DetachedKind::Files));
    }
}
