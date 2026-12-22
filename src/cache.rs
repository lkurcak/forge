//! Answers kept on disk between runs, a file each, with the `ETag` GitHub gave
//! them. Asked with it, GitHub says whether the answer still holds, and a
//! yes doesn't count against the rate limit.
//!
//! It only ever saves requests: when it can't be read or written, forge asks
//! again.

use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// How long an answer nothing asked for is kept.
const KEEP: Duration = Duration::from_hours(30 * 24);

pub struct Cache {
    dir: PathBuf,
}

pub struct Cached {
    pub etag: String,
    pub body: Vec<u8>,
}

impl Cache {
    /// The cache in `dir`, rid of what nothing asked for in a month.
    pub fn open(dir: PathBuf) -> Self {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let used = entry.metadata().and_then(|m| m.modified());
            if used.is_ok_and(|t| t.elapsed().is_ok_and(|age| age > KEEP)) {
                let _ = fs::remove_file(entry.path());
            }
        }
        Self { dir }
    }

    /// The file for `key`. Its first line is the key itself, since two may
    /// share a hash.
    fn path(&self, key: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        self.dir.join(format!("{:016x}", hasher.finish()))
    }

    pub fn get(&self, key: &str) -> Option<Cached> {
        let path = self.path(key);
        let bytes = fs::read(&path).ok()?;
        let mut parts = bytes.splitn(3, |&b| b == b'\n');
        if parts.next()? != key.as_bytes() {
            return None;
        }
        let etag = String::from_utf8(parts.next()?.to_vec()).ok()?;
        let body = parts.next()?.to_vec();
        touch(&path);
        Some(Cached { etag, body })
    }

    /// Keeps `body` under `key`. Written beside and renamed, so a forge
    /// running at the same time never reads half of it.
    pub fn put(&self, key: &str, etag: &str, body: &[u8]) {
        static WRITES: AtomicUsize = AtomicUsize::new(0);
        let n = WRITES.fetch_add(1, Ordering::Relaxed);
        let new = self.dir.join(format!("new-{}-{n}", std::process::id()));
        let bytes = [key.as_bytes(), b"\n", etag.as_bytes(), b"\n", body].concat();
        let written = fs::create_dir_all(&self.dir)
            .and_then(|()| fs::write(&new, bytes))
            .and_then(|()| fs::rename(&new, self.path(key)));
        if written.is_err() {
            let _ = fs::remove_file(&new);
        }
    }
}

/// Marks the file at `path` as used now.
fn touch(path: &Path) {
    if let Ok(file) = File::options().append(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_answers_and_drops_unused_ones() {
        let dir = std::env::temp_dir().join(format!("forge-cache-{}", std::process::id()));
        let cache = Cache::open(dir.clone());
        assert!(cache.get("a").is_none());
        cache.put("a", "\"1\"", b"one\ntwo\n");
        cache.put("b", "", b"");
        let a = cache.get("a").unwrap();
        assert_eq!(
            (a.etag.as_str(), &a.body[..]),
            ("\"1\"", &b"one\ntwo\n"[..])
        );
        assert_eq!(cache.get("b").unwrap().body, b"");

        // Another key's file under this one's hash is no answer.
        fs::copy(cache.path("a"), cache.path("c")).unwrap();
        assert!(cache.get("c").is_none());

        let old = File::options().append(true).open(cache.path("b")).unwrap();
        old.set_modified(SystemTime::now() - KEEP - Duration::from_secs(60))
            .unwrap();
        drop(old);
        let cache = Cache::open(dir.clone());
        assert!(cache.get("a").is_some());
        assert!(cache.get("b").is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
}
