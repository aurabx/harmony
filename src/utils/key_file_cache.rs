//! A cache for key material parsed from files, such as PEM public keys.
//!
//! The proxy builds middleware twice per request. Middleware that reads a key
//! file in its constructor would read and parse it each time (AURA-2675).
//! This cache keeps that cost to one `stat` per build, and still picks up a
//! rotated key on the next build.
//!
//! It follows `SpecCache` in the transform crate. `FileStamp` is repeated
//! here because the transform crate cannot depend on this crate.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

/// The file state a cached key was read from.
///
/// On unix this also holds the inode and change time. The kernel stamps the
/// modified time from a coarse clock, so two same-size writes within one
/// tick can share it. Tools such as `cp -p` and `rsync -t` can also restore
/// an old modified time. User space cannot set the change time, and an
/// atomic rename gives a new inode, so these catch both cases.
#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    /// None when the platform or filesystem gives no modified time.
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Why a key file could not be loaded.
#[derive(Debug)]
pub enum KeyFileError<E> {
    /// The file could not be stat'ed or read.
    Read(std::io::Error),
    /// The file was read, but the parser rejected its contents.
    Parse(E),
}

impl<E: fmt::Display> fmt::Display for KeyFileError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "{}", e),
            Self::Parse(e) => write!(f, "{}", e),
        }
    }
}

struct CachedKey<K> {
    stamp: FileStamp,
    key: Arc<K>,
}

/// Parsed keys of type `K`, keyed by the path string a config gives.
///
/// An entry is reused only while the file's [`FileStamp`] is unchanged, so a
/// rotated key applies on the next load. A failed read or parse is not
/// stored, and it removes any older entry for the path.
///
/// Keys are the path strings as given, so two spellings of one file get two
/// entries. A relative path is resolved against the current directory on
/// each load.
///
/// Entries are never evicted while their file still loads. A path dropped
/// from the config keeps its entry until the process exits. The map is
/// bounded by the number of distinct paths ever configured.
///
/// Outside unix the stamp is only the modified time and size. There, a
/// same-size replacement that restores the old modified time is not seen.
pub struct KeyFileCache<K> {
    entries: Mutex<HashMap<String, CachedKey<K>>>,
}

impl<K> Default for KeyFileCache<K> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<K> KeyFileCache<K> {
    /// Returns the key parsed from the file at `path`. The file is read and
    /// passed to `parse` only when it is new to the cache or has changed
    /// since it was read.
    pub fn load<E>(
        &self,
        path: &str,
        parse: impl FnOnce(&[u8]) -> Result<K, E>,
    ) -> Result<Arc<K>, KeyFileError<E>> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(e) => {
                self.lock().remove(path);
                return Err(KeyFileError::Read(e));
            }
        };
        let Some(stamp) = FileStamp::of(&metadata) else {
            // No modified time on this platform or filesystem, so a change
            // cannot be detected. Read every time, as before the cache.
            return read_key(path, parse);
        };

        if let Some(cached) = self.lock().get(path) {
            if cached.stamp == stamp {
                return Ok(Arc::clone(&cached.key));
            }
        }

        // Read without the lock held, so a slow read does not block other
        // keys. The file is stat'ed before it is read: if it changes in
        // between, the stored stamp is older than the file, and the next
        // load reads it again.
        let key = match read_key(path, parse) {
            Ok(key) => key,
            Err(e) => {
                self.lock().remove(path);
                return Err(e);
            }
        };
        self.lock().insert(
            path.to_string(),
            CachedKey {
                stamp,
                key: Arc::clone(&key),
            },
        );
        Ok(key)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, CachedKey<K>>> {
        // Every update is a single insert or remove, so the map is
        // consistent even if a panic poisoned the lock.
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn read_key<K, E>(
    path: &str,
    parse: impl FnOnce(&[u8]) -> Result<K, E>,
) -> Result<Arc<K>, KeyFileError<E>> {
    let bytes = std::fs::read(path).map_err(KeyFileError::Read)?;
    parse(&bytes).map(Arc::new).map_err(KeyFileError::Parse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    /// Stands in for a PEM parser: rejects any file that starts with "bad".
    fn parse_text(bytes: &[u8]) -> Result<String, String> {
        let text = String::from_utf8_lossy(bytes).to_string();
        if text.starts_with("bad") {
            Err(format!("cannot parse '{}'", text))
        } else {
            Ok(text)
        }
    }

    fn key_file(dir: &tempfile::TempDir, content: &str) -> String {
        let path = dir.path().join("key.pem");
        fs::write(&path, content).unwrap();
        path.to_string_lossy().to_string()
    }

    #[test]
    fn reuses_an_unchanged_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();

        let a = cache.load(&path, parse_text).unwrap();
        let b = cache
            .load(&path, |_| -> Result<String, String> {
                panic!("an unchanged file must not be parsed again")
            })
            .unwrap();

        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn reads_an_edited_file_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();
        let before = cache.load(&path, parse_text).unwrap();

        // Same size as the first key, so the modified time and the change
        // time are what differ.
        let later = SystemTime::now() + Duration::from_secs(5);
        fs::write(&path, "key-two").unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
        let after = cache.load(&path, parse_text).unwrap();

        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.as_str(), "key-two");

        // The modified time is put back, so the size and change time differ.
        fs::write(&path, "key-three-longer").unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
        assert_eq!(
            cache.load(&path, parse_text).unwrap().as_str(),
            "key-three-longer"
        );
    }

    /// A tool such as `rsync -t` writes new content of the same size and
    /// restores the old modified time. Only the change time differs.
    #[cfg(unix)]
    #[test]
    fn reads_a_same_size_edit_with_a_restored_modified_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();
        cache.load(&path, parse_text).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        // Change times have nanosecond fields, but some kernels stamp them
        // from a coarse clock. The wait makes sure the new one differs.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, "key-two").unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        assert_eq!(cache.load(&path, parse_text).unwrap().as_str(), "key-two");
    }

    /// A key rotated by an atomic rename gets a new inode.
    #[cfg(unix)]
    #[test]
    fn reads_a_file_replaced_by_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();
        cache.load(&path, parse_text).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        let staged = dir.path().join("key.pem.new");
        fs::write(&staged, "key-two").unwrap();
        let file = fs::File::options().write(true).open(&staged).unwrap();
        file.set_modified(modified).unwrap();
        fs::rename(&staged, &path).unwrap();

        assert_eq!(cache.load(&path, parse_text).unwrap().as_str(), "key-two");
    }

    #[test]
    fn fails_and_forgets_a_deleted_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();
        cache.load(&path, parse_text).unwrap();

        fs::remove_file(&path).unwrap();

        assert!(matches!(
            cache.load(&path, parse_text),
            Err(KeyFileError::Read(_))
        ));
        assert!(cache.lock().is_empty());
    }

    #[test]
    fn forgets_a_key_that_becomes_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "key-one");
        let cache = KeyFileCache::default();
        cache.load(&path, parse_text).unwrap();

        fs::write(&path, "bad key, and longer than before").unwrap();

        assert!(matches!(
            cache.load(&path, parse_text),
            Err(KeyFileError::Parse(_))
        ));
        assert!(cache.lock().is_empty());
    }

    #[test]
    fn does_not_store_a_bad_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_file(&dir, "bad key");
        let cache = KeyFileCache::default();

        assert!(matches!(
            cache.load(&path, parse_text),
            Err(KeyFileError::Parse(_))
        ));
        assert!(cache.lock().is_empty());

        // The same unchanged bad file is parsed again, not served from a
        // stored error.
        assert!(matches!(
            cache.load(&path, parse_text),
            Err(KeyFileError::Parse(_))
        ));

        fs::write(&path, "fixed-key").unwrap();
        assert_eq!(cache.load(&path, parse_text).unwrap().as_str(), "fixed-key");
    }
}
