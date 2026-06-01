//! In-memory study registry with optional disk-backed persistence.
//!
//! The registry is the runtime source of truth for which studies are loaded.
//! It is a write-through cache to `state.json` so a `scan_folder` survives
//! server restarts (Claude Desktop respawns the stdio server frequently). Only
//! lightweight study/series/image *metadata* is persisted — never pixel data.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::study::Study;

#[derive(Serialize, Deserialize, Default)]
struct StateFile {
    #[serde(default)]
    studies: Vec<Study>,
}

pub struct StudyRegistry {
    inner: Mutex<HashMap<String, Study>>,
    state_path: Option<PathBuf>,
}

impl StudyRegistry {
    pub fn new(state_path: Option<PathBuf>) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            state_path,
        }
    }

    /// Load studies from the configured state file, if any. A missing file is
    /// fine (fresh install). A corrupt file is fatal — it signals a bug or
    /// tampering we shouldn't silently paper over.
    pub fn load_from_disk(&self) -> Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| Error::StateFile {
            path: path.clone(),
            message: e.to_string(),
        })?;
        let state: StateFile = serde_json::from_str(&raw).map_err(|e| Error::StateFile {
            path: path.clone(),
            message: format!("parse: {e}"),
        })?;
        let mut inner = self.inner.lock().unwrap();
        inner.clear();
        for s in state.studies {
            inner.insert(s.id.clone(), s);
        }
        Ok(())
    }

    /// Insert or replace a set of freshly scanned studies. Returns the number
    /// that were newly added (i.e. not already present by id).
    pub fn upsert_many(&self, studies: Vec<Study>) -> Result<usize> {
        let mut added = 0;
        {
            let mut inner = self.inner.lock().unwrap();
            for s in studies {
                if !inner.contains_key(&s.id) {
                    added += 1;
                }
                inner.insert(s.id.clone(), s);
            }
        }
        self.persist()?;
        Ok(added)
    }

    pub fn get(&self, id: &str) -> Option<Study> {
        self.inner.lock().unwrap().get(id).cloned()
    }

    pub fn list(&self) -> Vec<Study> {
        let inner = self.inner.lock().unwrap();
        let mut v: Vec<Study> = inner.values().cloned().collect();
        // Most-recent study date first; undated studies sort last, then by id
        // for determinism.
        v.sort_by(|a, b| {
            b.date
                .cmp(&a.date)
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    #[allow(dead_code)] // used by tests and a natural part of the registry API
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().is_empty()
    }

    /// Drop every loaded study and clear the on-disk state. Returns the removed
    /// study ids so the caller can report what was cleared.
    pub fn clear(&self) -> Result<Vec<String>> {
        let removed: Vec<String> = {
            let mut inner = self.inner.lock().unwrap();
            let ids: Vec<String> = inner.keys().cloned().collect();
            inner.clear();
            ids
        };
        self.persist()?;
        Ok(removed)
    }

    fn persist(&self) -> Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let studies = self.list();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::StateFile {
                path: path.clone(),
                message: format!("mkdir parent: {e}"),
            })?;
        }
        let payload = StateFile { studies };
        let json = serde_json::to_string_pretty(&payload).map_err(|e| Error::StateFile {
            path: path.clone(),
            message: format!("serialize: {e}"),
        })?;
        // Atomic write: tmp + rename.
        let tmp_path = path.with_extension("tmp");
        std::fs::write(&tmp_path, &json).map_err(|e| Error::StateFile {
            path: tmp_path.clone(),
            message: format!("write tmp: {e}"),
        })?;
        std::fs::rename(&tmp_path, path).map_err(|e| Error::StateFile {
            path: path.clone(),
            message: format!("rename: {e}"),
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::study::{Modality, Series, Study};
    use std::path::PathBuf;

    fn study(id: &str, date: Option<&str>) -> Study {
        Study {
            id: id.into(),
            uid: format!("uid-{id}"),
            description: "Head".into(),
            date: date.map(|s| s.into()),
            series: vec![Series {
                id: "SE-1".into(),
                uid: "suid".into(),
                modality: Modality::Ct,
                modality_code: "CT".into(),
                number: Some(1),
                description: "axial".into(),
                modality_inferred: false,
                images: vec![],
            }],
            reports: vec![],
            source_dicomdir: PathBuf::from("/x/DICOMDIR"),
            disc_label: None,
        }
    }

    #[test]
    fn upsert_dedupes_by_id_and_counts_new() {
        let reg = StudyRegistry::new(None);
        assert_eq!(reg.upsert_many(vec![study("a", None), study("b", None)]).unwrap(), 2);
        // Re-adding "a" plus a new "c": only "c" is new.
        assert_eq!(reg.upsert_many(vec![study("a", None), study("c", None)]).unwrap(), 1);
        assert_eq!(reg.len(), 3);
    }

    #[test]
    fn list_sorts_newest_date_first() {
        let reg = StudyRegistry::new(None);
        reg.upsert_many(vec![
            study("old", Some("2019-01-01")),
            study("new", Some("2024-06-01")),
        ])
        .unwrap();
        let ids: Vec<String> = reg.list().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["new", "old"]);
    }

    #[test]
    fn clear_empties_registry() {
        let reg = StudyRegistry::new(None);
        reg.upsert_many(vec![study("a", None)]).unwrap();
        let removed = reg.clear().unwrap();
        assert_eq!(removed, vec!["a"]);
        assert!(reg.is_empty());
    }
}
