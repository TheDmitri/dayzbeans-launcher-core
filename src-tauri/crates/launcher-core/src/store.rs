//! JSON config store — the Tauri-side equivalent of the electron-store
//! `config.json` under userData. Supports the same dot-notation key semantics
//! (`get("a.b")` reads `{a: {b: ...}}`) since renderer code relies on them.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde_json::{Map, Value};

pub struct JsonStore {
    path: PathBuf,
    data: RwLock<Map<String, Value>>,
}

impl JsonStore {
    /// Loads `path` if it exists and parses, otherwise starts empty.
    /// A corrupt file is treated as empty (same recovery as electron-store's
    /// default) but never clobbered until the next successful `set`.
    pub fn open(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        let data = match std::fs::read_to_string(&path) {
            // A UTF-8 BOM (Notepad, PowerShell 5's Set-Content) is not JSON
            // whitespace to serde: without this the whole config, anonymous id
            // included, would read as empty and be overwritten.
            Ok(text) => serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            data: RwLock::new(data),
        })
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        let data = self.data.read().ok()?;
        let mut segments = key.split('.');
        let mut current = data.get(segments.next()?)?;
        for segment in segments {
            current = current.get(segment)?;
        }
        Some(current.clone())
    }

    /// `None` deletes the key — mirrors electron-store's `set(key, undefined)`.
    pub fn set(&self, key: &str, value: Option<Value>) -> std::io::Result<()> {
        // The write lock is held through the flush: two concurrent sets used to
        // race on the same tmp file outside the lock, and an older snapshot
        // could land on disk after a newer one.
        let mut data = self.data.write().map_err(|_| poisoned())?;
        {
            let mut map: &mut Map<String, Value> = &mut data;
            let mut segments = key.split('.').peekable();
            while let Some(segment) = segments.next() {
                if segments.peek().is_none() {
                    match &value {
                        Some(v) => {
                            map.insert(segment.to_owned(), v.clone());
                        }
                        None => {
                            map.remove(segment);
                        }
                    }
                    break;
                }
                let entry = map
                    .entry(segment.to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(Map::new());
                }
                map = entry.as_object_mut().expect("just ensured object");
            }
        }
        self.flush(&data)
    }

    fn flush(&self, data: &Map<String, Value>) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Write-then-rename so a crash mid-write cannot leave a truncated config;
        // synced first, or a power cut can rename an empty file into place.
        let tmp = tmp_path(&self.path);
        let result = (|| {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(data)?)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result?;
        // Persist the rename itself (directory entry). Unix only: Windows
        // cannot open a directory as a file.
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::File::open(parent).and_then(|d| d.sync_all());
        }
        Ok(())
    }
}

/// A tmp name unique to this process and write, so another process (or a
/// second store on the same file) never shares it.
fn tmp_path(path: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.tmp", std::process::id()));
    path.with_file_name(name)
}

fn poisoned() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, "store lock poisoned")
}
