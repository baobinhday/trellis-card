//! In-memory cache for parsed task directories.
//!
//! A task is re-parsed only when its directory signature (names, sizes and
//! timestamps of the files the scanner reads) changes. Checking a signature
//! needs `stat` calls only, so an unchanged task costs no file reads.
use crate::logging::lock_or_recover;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Results are not cached while any file is younger than this. Filesystem
/// timestamps are coarse (up to 2s on FAT) and toggling `[ ]` to `[x]` keeps
/// the size, so a second write inside one tick would otherwise go unnoticed.
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// Entry count that triggers the first sweep of deleted task directories.
const MIN_SWEEP_LEN: usize = 256;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FileStamp {
    name: OsString,
    is_dir: bool,
    len: u64,
    mtime: Option<SystemTime>,
    /// Catches edits that restore the old mtime. Always `(0, 0)` off Unix.
    ctime: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path, name: OsString) -> Self {
        /* Follow symlinks, like the scanner's own reads do. */
        match fs::metadata(path) {
            Ok(meta) => FileStamp {
                name,
                is_dir: meta.is_dir(),
                len: meta.len(),
                mtime: meta.modified().ok(),
                ctime: ctime(&meta),
            },
            Err(_) => FileStamp {
                name,
                is_dir: false,
                len: 0,
                mtime: None,
                ctime: (0, 0),
            },
        }
    }
}

#[cfg(unix)]
fn ctime(meta: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.ctime(), meta.ctime_nsec())
}

#[cfg(not(unix))]
fn ctime(_meta: &fs::Metadata) -> (i64, i64) {
    (0, 0)
}

/// Stamps of a task directory, its direct entries and its `research/` entries:
/// everything the task parsers look at.
#[derive(Debug, PartialEq, Eq)]
struct DirSignature(Vec<FileStamp>);

impl DirSignature {
    fn read(dir: &Path) -> Self {
        let mut stamps = vec![FileStamp::read(dir, OsString::new())];
        for prefix in ["", "research"] {
            let Ok(entries) = fs::read_dir(dir.join(prefix)) else {
                continue;
            };
            stamps.extend(entries.flatten().map(|entry| {
                let name = Path::new(prefix).join(entry.file_name());
                FileStamp::read(&entry.path(), name.into_os_string())
            }));
        }
        stamps.sort();
        DirSignature(stamps)
    }

    /// True when every file is old enough for its timestamp to be trusted.
    fn is_settled(&self, now: SystemTime) -> bool {
        self.0.iter().all(|stamp| {
            stamp
                .mtime
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= RACY_WINDOW)
        })
    }
}

/// Files outside the task directory whose existence influenced a parse,
/// with the answer seen at parse time.
pub type FileProbes = Vec<(PathBuf, bool)>;

struct Entry<T> {
    signature: DirSignature,
    probes: FileProbes,
    value: Arc<T>,
}

struct Entries<T> {
    by_dir: HashMap<PathBuf, Arc<Entry<T>>>,
    sweep_at: usize,
}

pub struct ScanCache<T> {
    entries: Mutex<Entries<T>>,
}

impl<T> ScanCache<T> {
    pub fn new() -> Self {
        ScanCache {
            entries: Mutex::new(Entries {
                by_dir: HashMap::new(),
                sweep_at: MIN_SWEEP_LEN,
            }),
        }
    }

    /// Return the cached value for `dir`, or run `parse` when anything it
    /// depends on changed. Failed parses (`None`) are never cached.
    pub fn get_or_parse(
        &self,
        dir: &Path,
        parse: impl FnOnce() -> Option<(T, FileProbes)>,
    ) -> Option<Arc<T>> {
        /* Clock and signature are taken before parsing: a write that lands
        during the parse leaves an outdated signature and forces a re-parse. */
        let now = SystemTime::now();
        let signature = DirSignature::read(dir);
        let cached = lock_or_recover(&self.entries).by_dir.get(dir).cloned();
        if let Some(entry) = cached {
            if entry.signature == signature
                && entry
                    .probes
                    .iter()
                    .all(|(path, seen)| path.is_file() == *seen)
            {
                return Some(entry.value.clone());
            }
        }

        let (value, probes) = parse()?;
        let value = Arc::new(value);
        if signature.is_settled(now) {
            self.insert(
                dir,
                Entry {
                    signature,
                    probes,
                    value: value.clone(),
                },
            );
        }
        Some(value)
    }

    fn insert(&self, dir: &Path, entry: Entry<T>) {
        let mut entries = lock_or_recover(&self.entries);
        entries.by_dir.insert(dir.to_path_buf(), Arc::new(entry));
        /* Archived or deleted tasks leave their old path behind. */
        if entries.by_dir.len() > entries.sweep_at {
            entries.by_dir.retain(|path, _| path.is_dir());
            entries.sweep_at = (entries.by_dir.len() * 2).max(MIN_SWEEP_LEN);
        }
    }
}

/// Move every timestamp below `dir` outside the racy window so tests can hit
/// the cache without sleeping.
#[cfg(all(test, unix))]
pub fn backdate(dir: &Path, age: Duration) {
    let time = SystemTime::now() - age;
    for entry in fs::read_dir(dir).unwrap().flatten() {
        if entry.path().is_dir() {
            backdate(&entry.path(), age);
        } else {
            fs::File::options()
                .append(true)
                .open(entry.path())
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
    }
    fs::File::open(dir).unwrap().set_modified(time).unwrap();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;

    const OLD: Duration = Duration::from_secs(60);

    struct Fixture {
        dir: PathBuf,
        cache: ScanCache<String>,
        parses: Cell<usize>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "trellis-card-scan-cache-{tag}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("research")).unwrap();
            fs::write(dir.join("prd.md"), "- [ ] a").unwrap();
            fs::write(dir.join("research/notes.md"), "notes").unwrap();
            Fixture {
                dir,
                cache: ScanCache::new(),
                parses: Cell::new(0),
            }
        }

        fn read(&self, probes: FileProbes) -> String {
            let value = self.cache.get_or_parse(&self.dir, || {
                self.parses.set(self.parses.get() + 1);
                let content = fs::read_to_string(self.dir.join("prd.md")).ok()?;
                Some((content, probes))
            });
            value.unwrap().to_string()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn unchanged_directory_is_parsed_once() {
        let f = Fixture::new("hit");
        backdate(&f.dir, OLD);
        assert_eq!(f.read(vec![]), "- [ ] a");
        assert_eq!(f.read(vec![]), "- [ ] a");
        assert_eq!(f.parses.get(), 1);
    }

    #[test]
    fn same_size_edit_and_research_change_are_noticed() {
        let f = Fixture::new("edit");
        backdate(&f.dir, OLD);
        f.read(vec![]);

        fs::write(f.dir.join("prd.md"), "- [x] a").unwrap();
        backdate(&f.dir, OLD / 2);
        assert_eq!(f.read(vec![]), "- [x] a");
        assert_eq!(f.parses.get(), 2);

        fs::write(f.dir.join("research/notes.md"), "longer notes").unwrap();
        f.read(vec![]);
        assert_eq!(f.parses.get(), 3);
    }

    #[test]
    fn recently_written_files_are_not_cached() {
        let f = Fixture::new("racy");
        f.read(vec![]);
        f.read(vec![]);
        assert_eq!(f.parses.get(), 2);
    }

    #[test]
    fn changed_probe_invalidates_entry() {
        let f = Fixture::new("probe");
        let outside = f.dir.with_extension("index.md");
        let _ = fs::remove_file(&outside);
        backdate(&f.dir, OLD);
        f.read(vec![(outside.clone(), false)]);
        f.read(vec![(outside.clone(), false)]);
        assert_eq!(f.parses.get(), 1);

        fs::write(&outside, "index").unwrap();
        f.read(vec![(outside.clone(), true)]);
        assert_eq!(f.parses.get(), 2);
        fs::remove_file(&outside).unwrap();
    }

    #[test]
    fn failed_parse_is_retried() {
        let f = Fixture::new("fail");
        backdate(&f.dir, OLD);
        assert!(f.cache.get_or_parse(&f.dir, || None).is_none());
        assert_eq!(f.read(vec![]), "- [ ] a");
        assert_eq!(f.parses.get(), 1);
    }
}
