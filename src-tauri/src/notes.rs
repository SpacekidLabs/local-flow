use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        RwLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

const NOTE_SCHEMA_VERSION: u32 = 1;
const PREVIEW_CHARACTER_LIMIT: usize = 180;
static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSummary {
    pub id: String,
    pub title: String,
    pub preview: String,
    #[serde(rename = "created_at")]
    pub created_at_ms: u64,
    #[serde(rename = "updated_at")]
    pub updated_at_ms: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    #[serde(default = "current_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub title: String,
    pub body: String,
    #[serde(rename = "created_at")]
    pub created_at_ms: u64,
    #[serde(rename = "updated_at")]
    pub updated_at_ms: u64,
    #[serde(default = "initial_revision")]
    pub revision: u64,
}

#[derive(Debug, Error)]
pub enum NotesError {
    #[error("Invalid note identifier.")]
    InvalidId,
    #[error("Note {0} was not found.")]
    NotFound(String),
    #[error(
        "Note {id} changed before it could be saved (expected revision {expected}, current revision {actual})."
    )]
    RevisionConflict {
        id: String,
        expected: u64,
        actual: u64,
    },
    #[error("Note {0} is not a valid LocalFlow note.")]
    InvalidNote(String),
    #[error("The notes store is unavailable.")]
    LockPoisoned,
    #[error("Could not access local notes: {0}")]
    Io(#[from] io::Error),
    #[error("Could not decode local note: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct NotesStore {
    directory: PathBuf,
    index: RwLock<HashMap<String, NoteSummary>>,
}

impl NotesStore {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, NotesError> {
        let directory = path.as_ref().to_path_buf();
        fs::create_dir_all(&directory)?;
        secure_directory(&directory)?;

        let mut index = HashMap::new();
        for entry in fs::read_dir(&directory)? {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file()
                || entry.path().extension().and_then(|value| value.to_str()) != Some("json")
            {
                continue;
            }

            let Some(id) = entry
                .path()
                .file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if !is_valid_note_id(&id) {
                continue;
            }

            match read_note_file(&entry.path(), &id) {
                Ok(note) => {
                    index.insert(id, note.summary());
                }
                Err(error) => {
                    // A single damaged note must not make every other local note unavailable.
                    // Leave the file untouched so it can be recovered manually.
                    eprintln!(
                        "LocalFlow notes: skipped unreadable note file {}: {error}",
                        entry.path().display()
                    );
                }
            }
        }

        Ok(Self {
            directory,
            index: RwLock::new(index),
        })
    }

    pub fn list(&self, query: &str, limit: usize) -> Result<Vec<NoteSummary>, NotesError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let summaries = self
            .index
            .read()
            .map_err(|_| NotesError::LockPoisoned)?
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let tokens = normalized_query_tokens(query);

        let mut matches = Vec::with_capacity(summaries.len());
        for summary in summaries {
            let rank = if tokens.is_empty() {
                Some(0)
            } else {
                self.search_rank(&summary, &tokens)?
            };
            if let Some(rank) = rank {
                matches.push((rank, summary));
            }
        }

        matches.sort_by(|(left_rank, left), (right_rank, right)| {
            left_rank
                .cmp(right_rank)
                .then_with(|| right.updated_at_ms.cmp(&left.updated_at_ms))
                .then_with(|| right.revision.cmp(&left.revision))
                .then_with(|| left.id.cmp(&right.id))
        });
        matches.truncate(limit);
        Ok(matches.into_iter().map(|(_, summary)| summary).collect())
    }

    pub fn read(&self, id: &str) -> Result<Note, NotesError> {
        validate_note_id(id)?;
        let index = self.index.read().map_err(|_| NotesError::LockPoisoned)?;
        if !index.contains_key(id) {
            return Err(NotesError::NotFound(id.to_owned()));
        }
        read_note_file(&self.note_path(id), id)
    }

    pub fn create(&self, title: String, body: String) -> Result<Note, NotesError> {
        let mut index = self.index.write().map_err(|_| NotesError::LockPoisoned)?;
        let id = self.unique_id(&index);
        let now = now_ms();
        let note = Note {
            schema_version: NOTE_SCHEMA_VERSION,
            id: id.clone(),
            title,
            body,
            created_at_ms: now,
            updated_at_ms: now,
            revision: 1,
        };

        self.write_atomic(&note)?;
        index.insert(id, note.summary());
        Ok(note)
    }

    pub fn save(
        &self,
        id: &str,
        title: String,
        body: String,
        base_revision: u64,
    ) -> Result<Note, NotesError> {
        validate_note_id(id)?;
        let mut index = self.index.write().map_err(|_| NotesError::LockPoisoned)?;
        let current = index
            .get(id)
            .cloned()
            .ok_or_else(|| NotesError::NotFound(id.to_owned()))?;
        if current.revision != base_revision {
            return Err(NotesError::RevisionConflict {
                id: id.to_owned(),
                expected: base_revision,
                actual: current.revision,
            });
        }

        let note = Note {
            schema_version: NOTE_SCHEMA_VERSION,
            id: id.to_owned(),
            title,
            body,
            created_at_ms: current.created_at_ms,
            updated_at_ms: now_ms().max(current.updated_at_ms.saturating_add(1)),
            revision: current.revision.saturating_add(1),
        };

        self.write_atomic(&note)?;
        index.insert(id.to_owned(), note.summary());
        Ok(note)
    }

    pub fn delete(&self, id: &str) -> Result<(), NotesError> {
        validate_note_id(id)?;
        let mut index = self.index.write().map_err(|_| NotesError::LockPoisoned)?;
        if !index.contains_key(id) {
            return Err(NotesError::NotFound(id.to_owned()));
        }

        fs::remove_file(self.note_path(id))?;
        index.remove(id);
        sync_directory(&self.directory);
        Ok(())
    }

    fn search_rank(
        &self,
        summary: &NoteSummary,
        tokens: &[String],
    ) -> Result<Option<u8>, NotesError> {
        let title = summary.title.to_lowercase();
        let preview = summary.preview.to_lowercase();
        let summary_text = format!("{title}\n{preview}");
        let phrase = tokens.join(" ");

        if tokens.iter().all(|token| summary_text.contains(token)) {
            return Ok(Some(rank_match(&title, &preview, &phrase)));
        }

        // Bodies stay off the in-memory list index. Read one only when a query cannot be
        // answered by the title/preview metadata.
        let note = read_note_file(&self.note_path(&summary.id), &summary.id)?;
        let body = note.body.to_lowercase();
        let searchable = format!("{title}\n{body}");
        if !tokens.iter().all(|token| searchable.contains(token)) {
            return Ok(None);
        }
        Ok(Some(rank_match(&title, &preview, &phrase).max(4)))
    }

    fn unique_id(&self, index: &HashMap<String, NoteSummary>) -> String {
        loop {
            let counter = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default();
            let id = format!("{nanos:032x}-{:08x}-{counter:016x}", std::process::id());
            if !index.contains_key(&id) && !self.note_path(&id).exists() {
                return id;
            }
        }
    }

    fn note_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    fn write_atomic(&self, note: &Note) -> Result<(), NotesError> {
        let bytes = serde_json::to_vec_pretty(note)?;
        let temporary = self.directory.join(format!(
            ".{}.tmp-{}-{:016x}",
            note.id,
            std::process::id(),
            UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let destination = self.note_path(&note.id);

        let result = (|| -> Result<(), NotesError> {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &destination)?;
            secure_file(&destination)?;
            sync_directory(&self.directory);
            Ok(())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

impl Note {
    fn summary(&self) -> NoteSummary {
        NoteSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            preview: note_preview(&self.body),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            revision: self.revision,
        }
    }
}

fn current_schema_version() -> u32 {
    NOTE_SCHEMA_VERSION
}

fn initial_revision() -> u64 {
    1
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

fn read_note_file(path: &Path, expected_id: &str) -> Result<Note, NotesError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(NotesError::InvalidNote(expected_id.to_owned()));
    }

    let raw = fs::read_to_string(path)?;
    let note = serde_json::from_str::<Note>(&raw)?;
    if note.id != expected_id
        || note.schema_version != NOTE_SCHEMA_VERSION
        || note.revision == 0
        || !is_valid_note_id(&note.id)
    {
        return Err(NotesError::InvalidNote(expected_id.to_owned()));
    }
    Ok(note)
}

fn validate_note_id(id: &str) -> Result<(), NotesError> {
    if is_valid_note_id(id) {
        Ok(())
    } else {
        Err(NotesError::InvalidId)
    }
}

fn is_valid_note_id(id: &str) -> bool {
    (8..=96).contains(&id.len())
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn normalized_query_tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|token| !token.is_empty())
        .collect()
}

fn rank_match(title: &str, preview: &str, phrase: &str) -> u8 {
    if title == phrase {
        0
    } else if title.starts_with(phrase) {
        1
    } else if title.contains(phrase) {
        2
    } else if preview.contains(phrase) {
        3
    } else {
        4
    }
}

fn note_preview(body: &str) -> String {
    let normalized = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = normalized.chars();
    let mut preview = characters
        .by_ref()
        .take(PREVIEW_CHARACTER_LIMIT)
        .collect::<String>();
    if characters.next().is_some() {
        preview.push('…');
    }
    preview
}

fn secure_directory(path: &Path) -> Result<(), io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn secure_file(path: &Path) -> Result<(), io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn sync_directory(path: &Path) {
    if let Ok(directory) = File::open(path) {
        let _ = directory.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::{Note, NotesError, NotesStore};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Barrier},
        thread,
    };

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "localflow-notes-{name}-{}-{}",
                std::process::id(),
                super::UNIQUE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_reads_and_reloads_unicode_multiline_notes() {
        let directory = TestDirectory::new("roundtrip");
        let store = NotesStore::load(directory.path()).expect("load notes store");
        let created = store
            .create(
                "Café planning 🗒".to_owned(),
                "First line\n\n第二行\nLast line".to_owned(),
            )
            .expect("create note");

        assert_eq!(store.read(&created.id).expect("read note"), created);
        let summaries = store.list("", 20).expect("list notes");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].title, "Café planning 🗒");
        assert_eq!(summaries[0].preview, "First line 第二行 Last line");

        let serialized = fs::read_to_string(directory.path().join(format!("{}.json", created.id)))
            .expect("read persisted note");
        assert!(serialized.contains("\"created_at\""));
        assert!(serialized.contains("\"updated_at\""));
        assert!(!serialized.contains("created_at_ms"));

        drop(store);
        let reloaded = NotesStore::load(directory.path()).expect("reload notes store");
        assert_eq!(reloaded.read(&created.id).expect("read reloaded"), created);
    }

    #[test]
    fn saves_with_revisions_and_preserves_data_after_conflicts() {
        let directory = TestDirectory::new("revision");
        let store = NotesStore::load(directory.path()).expect("load notes store");
        let created = store
            .create("Draft".to_owned(), "Version one".to_owned())
            .expect("create note");
        let saved = store
            .save(
                &created.id,
                "Final".to_owned(),
                "Version two".to_owned(),
                created.revision,
            )
            .expect("save note");

        assert_eq!(saved.revision, created.revision + 1);
        assert!(saved.updated_at_ms > created.updated_at_ms);
        let conflict = store
            .save(
                &created.id,
                "Stale".to_owned(),
                "Must not win".to_owned(),
                created.revision,
            )
            .expect_err("stale revision should fail");
        assert!(matches!(
            conflict,
            NotesError::RevisionConflict {
                expected: 1,
                actual: 2,
                ..
            }
        ));
        assert_eq!(store.read(&created.id).expect("read saved note"), saved);

        let temporary_files = fs::read_dir(directory.path())
            .expect("read notes directory")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(temporary_files, 0);
    }

    #[test]
    fn searches_titles_previews_and_full_bodies_without_caching_bodies() {
        let directory = TestDirectory::new("search");
        let store = NotesStore::load(directory.path()).expect("load notes store");
        let title_match = store
            .create("Project Atlas".to_owned(), "Ordinary body".to_owned())
            .expect("create title match");
        let body_match = store
            .create(
                "Meeting".to_owned(),
                "Discuss Project milestones, then the hidden zephyr detail.".to_owned(),
            )
            .expect("create body match");
        store
            .create("Unrelated".to_owned(), "Nothing relevant".to_owned())
            .expect("create unrelated note");

        let project = store.list("PROJECT", 10).expect("search project");
        assert_eq!(project.len(), 2);
        assert_eq!(project[0].id, title_match.id);
        assert_eq!(project[1].id, body_match.id);

        let body_only = store.list("meeting ZEPHYR", 10).expect("search body");
        assert_eq!(body_only.len(), 1);
        assert_eq!(body_only[0].id, body_match.id);
        assert_eq!(store.list("project", 1).expect("limited search").len(), 1);
    }

    #[test]
    fn rejects_unsafe_ids_and_removes_deleted_notes() {
        let directory = TestDirectory::new("delete");
        let store = NotesStore::load(directory.path()).expect("load notes store");
        let note = store
            .create("Temporary".to_owned(), "Delete me".to_owned())
            .expect("create note");

        assert!(matches!(
            store.read("../settings"),
            Err(NotesError::InvalidId)
        ));
        assert!(matches!(
            store.delete("note.json"),
            Err(NotesError::InvalidId)
        ));
        store.delete(&note.id).expect("delete note");
        assert!(matches!(store.read(&note.id), Err(NotesError::NotFound(_))));
        assert!(store.list("", 10).expect("list notes").is_empty());
        assert!(!directory.path().join(format!("{}.json", note.id)).exists());
    }

    #[test]
    fn concurrent_saves_allow_only_one_writer_for_a_revision() {
        let directory = TestDirectory::new("concurrent");
        let store = Arc::new(NotesStore::load(directory.path()).expect("load notes store"));
        let note = store
            .create("Shared".to_owned(), "Initial".to_owned())
            .expect("create note");
        let barrier = Arc::new(Barrier::new(3));

        let handles = ["Writer A", "Writer B"].map(|body| {
            let store = store.clone();
            let barrier = barrier.clone();
            let id = note.id.clone();
            let revision = note.revision;
            thread::spawn(move || {
                barrier.wait();
                store.save(&id, "Shared".to_owned(), body.to_owned(), revision)
            })
        });
        barrier.wait();
        let results = handles.map(|handle| handle.join().expect("save thread"));

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(NotesError::RevisionConflict { .. })))
                .count(),
            1
        );
        assert_eq!(store.read(&note.id).expect("read winner").revision, 2);
    }

    #[test]
    fn load_skips_malformed_and_temporary_files_without_destroying_them() {
        let directory = TestDirectory::new("damaged");
        fs::create_dir_all(directory.path()).expect("create notes directory");
        let malformed = directory.path().join("deadbeef.json");
        let temporary = directory.path().join(".deadbeef.tmp-1");
        fs::write(&malformed, "not JSON").expect("write malformed note");
        fs::write(&temporary, "partial write").expect("write temporary note");

        let store = NotesStore::load(directory.path()).expect("load notes store");
        assert!(store.list("", 10).expect("list notes").is_empty());
        assert!(malformed.exists());
        assert!(temporary.exists());
    }

    #[test]
    fn missing_schema_and_revision_fields_gain_safe_defaults() {
        let directory = TestDirectory::new("legacy");
        fs::create_dir_all(directory.path()).expect("create notes directory");
        let id = "deadbeef-00000001";
        fs::write(
            directory.path().join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","title":"Legacy","body":"Plain text","created_at":1,"updated_at":2}}"#
            ),
        )
        .expect("write legacy note");

        let store = NotesStore::load(directory.path()).expect("load notes store");
        let note: Note = store.read(id).expect("read legacy note");
        assert_eq!(note.schema_version, 1);
        assert_eq!(note.revision, 1);
    }
}
