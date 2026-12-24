//! Notices changes made in Google Drive soon after they happen, so that synced folders need
//! not wait for the regular round. Asks Google what changed since last time, which is far
//! cheaper than listing the folders.

use std::collections::HashMap;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::google::{self, Google};
use crate::rclone;
use crate::settings::{Settings, Shared, SyncPair};
use crate::sync::SyncManager;
use crate::util::lock;

const EVERY: Duration = Duration::from_secs(15);
const MAX_WAIT: Duration = Duration::from_secs(300);
/// More folders than this to look up at once: just sync everything.
const MAX_LOOKUPS: usize = 200;
const MAX_KNOWN: usize = 20_000;
const MAX_DEPTH: usize = 100;

/// Watches until dropped.
pub struct ChangeWatcher(#[allow(dead_code)] Sender<()>);

impl ChangeWatcher {
    pub fn new(settings: Shared, sync: SyncManager) -> Self {
        Self::with_api(settings, sync, google::API, EVERY)
    }

    pub fn with_api(settings: Shared, sync: SyncManager, base: &str, every: Duration) -> Self {
        let (alive, dropped) = channel();
        let mut watch = Watch { google: Google::new(base), ..Default::default() };
        std::thread::spawn(move || {
            let mut wait = every;
            while dropped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                let s = lock(&settings).clone();
                match watch.poll(&s) {
                    Ok(ids) => {
                        wait = every;
                        for id in ids {
                            log::info!("change in Drive: syncing {id}");
                            sync.touched(&id);
                        }
                    }
                    Err(e) => {
                        if wait == every {
                            log::info!("watching Drive for changes: {e:#}");
                        }
                        wait = (wait * 2).min(MAX_WAIT.max(every));
                    }
                }
            }
        });
        Self(alive)
    }
}

impl Default for Google {
    fn default() -> Self {
        Self::new(google::API)
    }
}

#[derive(Default)]
struct Watch {
    google: Google,
    account: String,
    /// Where to continue in Google's list of changes
    position: Option<String>,
    /// Folder IDs of the synced folders, by pair ID
    roots: HashMap<String, String>,
    /// Parent of each folder met so far
    parents: HashMap<String, Option<String>>,
}

impl Watch {
    /// IDs of the pairs to sync.
    fn poll(&mut self, s: &Settings) -> Result<Vec<String>> {
        // The first sync may still have to create the Drive folder.
        let pairs: Vec<&SyncPair> = s.pairs.iter().filter(|p| p.remote == s.account && p.initialized).collect();
        if self.account != s.account || pairs.is_empty() || s.sync_paused {
            // Resuming syncs everything, so nothing is missed.
            let google = std::mem::take(&mut self.google);
            *self = Self { google, account: s.account.clone(), ..Default::default() };
        }
        if pairs.is_empty() || s.sync_paused {
            return Ok(Vec::new());
        }
        let mut token = google::access_token(&s.account)?;
        let Some(position) = self.position.clone() else {
            let v = self.google.call("changes/startPageToken", &[], &s.account, &mut token)?;
            self.position = Some(v["startPageToken"].as_str().context("no start position")?.into());
            // Changes from before this moment, e.g. while the app was offline or starting
            return Ok(pairs.iter().map(|p| p.id.clone()).collect());
        };
        let (changes, next) = self.changes(position, &s.account, &mut token).inspect_err(|e| {
            // Start over if Google rejects the position. After network trouble, continue from it.
            if matches!(google::status(e), Some(400 | 404 | 410)) {
                self.position = None;
            }
        })?;
        let hit = if changes.is_empty() { Vec::new() } else { self.affected(&changes, &pairs, &s.account, &mut token)? };
        // Only now: after an error the same changes are looked at again.
        self.position = Some(next);
        Ok(hit)
    }

    fn changes(&self, mut position: String, account: &str, token: &mut String) -> Result<(Vec<Value>, String)> {
        let mut found = Vec::new();
        loop {
            let query = [
                ("pageToken", position.as_str()), ("pageSize", "1000"), ("spaces", "drive"),
                ("supportsAllDrives", "true"), ("includeItemsFromAllDrives", "true"),
                ("fields", "nextPageToken,newStartPageToken,changes(changeType,fileId,removed,file(parents))"),
            ];
            let mut v = self.google.call("changes", &query, account, token)?;
            if let Value::Array(list) = v["changes"].take() {
                found.extend(list.into_iter().filter(|c| c["changeType"] != "drive"));
            }
            if let Some(end) = v["newStartPageToken"].as_str() {
                return Ok((found, end.into()));
            }
            position = v["nextPageToken"].as_str().context("incomplete list of changes")?.into();
        }
    }

    fn affected(&mut self, changes: &[Value], pairs: &[&SyncPair], account: &str, token: &mut String) -> Result<Vec<String>> {
        let all = || pairs.iter().map(|p| p.id.clone()).collect();
        // For something gone for good, Google doesn't say where it was.
        if changes.iter().any(|c| c["removed"] == true) {
            return Ok(all());
        }
        self.roots.retain(|id, _| pairs.iter().any(|p| p.id == *id));
        let (mut hit, mut lookups) = (Vec::new(), 0);
        for pair in pairs {
            if !self.roots.contains_key(&pair.id) {
                match self.root(pair, account, token) {
                    Ok(root) => drop(self.roots.insert(pair.id.clone(), root)),
                    // Probably gone. The sync tells the user, and the other folders go on.
                    Err(_) => hit.push(pair.id.clone()),
                }
            }
        }
        if self.parents.len() > MAX_KNOWN {
            self.parents.clear();
        }
        let changed: Vec<(&str, Option<String>)> = changes.iter()
            .filter_map(|c| Some((c["fileId"].as_str()?, c["file"]["parents"][0].as_str().map(str::to_string)))).collect();
        // Folders may have moved, so correct what is known before using it.
        for (id, parent) in &changed {
            if let Some(known) = self.parents.get_mut(*id) {
                known.clone_from(parent);
            }
        }
        for (id, parent) in &changed {
            let (mut at, mut depth) = (Some(id.to_string()), 0);
            while let Some(folder) = at {
                hit.extend(self.roots.iter().filter(|(_, root)| **root == folder).map(|(pair, _)| pair.clone()));
                depth += 1;
                at = if depth == 1 {
                    parent.clone()
                } else if let Some(known) = self.parents.get(&folder) {
                    known.clone()
                } else {
                    lookups += 1;
                    if lookups > MAX_LOOKUPS {
                        return Ok(all());
                    }
                    let up = self.parent(&folder, account, token)?;
                    self.parents.insert(folder, up.clone());
                    up
                };
                if depth > MAX_DEPTH {
                    break;
                }
            }
        }
        // A synced folder that itself changed may have been renamed or replaced.
        self.roots.retain(|_, root| !changed.iter().any(|(id, _)| id == root));
        hit.sort();
        hit.dedup();
        Ok(hit)
    }

    fn parent(&self, folder: &str, account: &str, token: &mut String) -> Result<Option<String>> {
        match self.google.call(&format!("files/{folder}"), &[("fields", "parents"), ("supportsAllDrives", "true")], account, token) {
            Ok(v) => Ok(v["parents"][0].as_str().map(str::to_string)),
            // In someone else's Drive
            Err(e) if matches!(google::status(&e), Some(403 | 404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn root(&self, pair: &SyncPair, account: &str, token: &mut String) -> Result<String> {
        if !pair.remote_path.is_empty() {
            return rclone::item_id(&pair.target());
        }
        if !pair.computer_id.is_empty() {
            return Ok(pair.computer_id.clone());
        }
        let v = self.google.call("files/root", &[("fields", "id")], account, token)?;
        Ok(v["id"].as_str().context("no ID for My Drive")?.into())
    }
}
