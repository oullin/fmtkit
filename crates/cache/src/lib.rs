//! The outcome cache.
//!
//! A file whose bytes, path, fmtkit version, outcome-relevant configuration,
//! and mode match a stored entry reuses the stored [`FileOutcome`] without
//! being parsed. A hit never needs the formatter: format-mode outcomes are
//! stored only when there was nothing to write, and check mode writes nothing,
//! so its outcomes are stored whether or not formatting would change the file.
//! Failed outcomes are never stored. Entries live in the user cache directory, one
//! store per repository root. Every failure degrades to a miss.
//!
//! A store also keeps a few marks: opaque keys a caller sets when a check
//! that is not tied to one file passed (`go vet` over a module), so a later
//! run with the same inputs can skip it. Only the most recently used
//! [`MARKS`] survive a flush.
//!
//! A store is one `postcard` file at `<cache dir>/fmtkit/v2/<blake3(root)>.bin`,
//! where the cache directory is the platform's (`~/Library/Caches` on macOS,
//! `$XDG_CACHE_HOME` or `~/.cache` on Linux). `FMTKIT_CACHE_DIR` replaces the
//! whole `<cache dir>/fmtkit/v2` prefix. The file is read once, on first use,
//! and rewritten atomically by [`Cache::flush`] when the run stored something
//! new. A process that runs many times keeps one `Cache` and calls
//! [`Cache::next_run`] before each run.

mod wire;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use fmtkit_core::{Diagnostic, FileOutcome, Mode};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// Names a directory that holds the stores instead of `<cache dir>/fmtkit/v2`.
pub const CACHE_DIR_ENV: &str = "FMTKIT_CACHE_DIR";

/// Past this many entries, a flush keeps only the entries this run used.
pub const BUDGET: usize = 200_000;

/// How much older than the run a file's modification time must be before its
/// stamp is trusted; coarse file systems keep two-second timestamps.
pub const SETTLE: Duration = Duration::from_secs(2);

/// Leads every store file; bump it when the layout changes.
const MAGIC: &[u8; 8] = b"fmtkit\x02\x05";

const SHARDS: usize = 16;

/// How many marks a store keeps.
pub const MARKS: usize = 64;

/// The digest a lookup is keyed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(pub [u8; 32]);

pub struct Cache {
    store: Option<Box<Store>>,
}

/// What a file's metadata says about its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    /// Nanoseconds since the Unix epoch.
    mtime: i64,
    ctime: i64,
}

/// A file that was read because no stored outcome matched its stamp.
pub struct Fresh {
    pub bytes: Vec<u8>,
    pub key: Key,
    mode: Mode,
    /// The path's key and the stamp taken before the read.
    stamp: Option<(Key, Stamp)>,
}

pub enum Lookup {
    Hit(FileOutcome),
    Miss(Fresh),
}

struct Store {
    path: PathBuf,
    #[cfg(unix)]
    root: PathBuf,
    #[cfg(unix)]
    root_fd: RwLock<Option<(u64, u64, std::os::fd::OwnedFd)>>,
    /// Pre-hashed `(version, config_hash, mode)` prefixes for [`Cache::key`].
    key_prefix: [blake3::Hasher; 2],
    /// Pre-hashed `(config_hash, mode)` prefixes for [`Store::path_key`].
    path_prefix: [blake3::Hasher; 2],
    /// Stamps modified at or after this many nanoseconds are not remembered.
    settled: AtomicI64,
    tables: OnceLock<Tables>,
    /// Whether a put added or replaced an entry since the store was read.
    dirty: AtomicBool,
}

type VetEntry = ([u8; 32], Box<[u8]>);

struct Tables {
    /// Raw bytes loaded from disk so loaded `Slot`s borrow slice ranges with
    /// zero per-entry heap allocations.
    backing: Vec<u8>,
    outcomes: Shards<Slot>,
    /// Path key to the stamp the path had and the content key it held then.
    stamps: Shards<(Stamp, Key)>,
    /// Least recently used first.
    marks: Mutex<Vec<[u8; 32]>>,
    /// Cached `go vet` outcomes (least recently used first), postcard-encoded `Vec<wire::Finding>`.
    vet: Mutex<Vec<VetEntry>>,
}

struct Shards<V>([RwLock<FxHashMap<[u8; 32], V>>; SHARDS]);

enum Encoded {
    /// Byte range into [`Tables::backing`].
    Slice(u32, u32),
    /// Newly inserted entry from this run.
    Owned(Box<[u8]>),
}

impl Encoded {
    fn as_bytes<'a>(&'a self, backing: &'a [u8]) -> &'a [u8] {
        match self {
            Self::Slice(start, end) => &backing[*start as usize..*end as usize],
            Self::Owned(bytes) => bytes,
        }
    }
}

/// An outcome kept encoded: a run decodes only the outcomes it hits, on the
/// worker that hits them, and a store of thousands of findings loads from a
/// single backing buffer with zero per-entry allocations.
struct Slot {
    encoded: Encoded,
    /// Hit or put during this run, so kept when the store is pruned.
    used: AtomicBool,
}

#[derive(Serialize, Deserialize)]
struct Stored<'a> {
    version: &'a str,
    /// Each outcome as `postcard`-encoded [`wire::Outcome`].
    #[serde(borrow)]
    entries: Vec<([u8; 32], &'a [u8])>,
    stamps: Vec<([u8; 32], Stamp, [u8; 32])>,
    marks: Vec<[u8; 32]>,
    #[serde(borrow)]
    vet: Vec<([u8; 32], &'a [u8])>,
}

impl Cache {
    /// Open the store for `root`. A disabled cache misses every lookup and
    /// stores nothing. With no usable cache directory the cache is disabled.
    pub fn open(root: &Path, config_hash: [u8; 32], enabled: bool) -> Self {
        match directory() {
            Some(dir) if enabled => Self::open_in(&dir, root, config_hash),
            _ => Self::disabled(),
        }
    }

    /// Open the store for `root` inside `dir`, ignoring the environment.
    pub fn open_in(dir: &Path, root: &Path, config_hash: [u8; 32]) -> Self {
        let path = dir.join(format!("{}.bin", name(root)));
        let make_key = |mode: Mode| {
            let mut hasher = blake3::Hasher::new();

            hasher.update(&(fmtkit_core::VERSION.len() as u64).to_le_bytes());
            hasher.update(fmtkit_core::VERSION.as_bytes());
            hasher.update(&config_hash);
            hasher.update(&[mode_byte(mode)]);
            hasher
        };
        let make_path = |mode: Mode| {
            let mut hasher = blake3::Hasher::new();

            hasher.update(&config_hash);
            hasher.update(&[mode_byte(mode)]);
            hasher
        };

        #[cfg(unix)]
        let root_fd = RwLock::new(open_root_dir(root));

        let store = Store {
            path,
            #[cfg(unix)]
            root: root.to_path_buf(),
            #[cfg(unix)]
            root_fd,
            key_prefix: [make_key(Mode::Format), make_key(Mode::Check)],
            path_prefix: [make_path(Mode::Format), make_path(Mode::Check)],
            settled: AtomicI64::new(settled_before(SystemTime::now())),
            tables: OnceLock::new(),
            dirty: AtomicBool::new(false),
        };

        Self { store: Some(Box::new(store)) }
    }

    /// Begin another run with this cache: stamps from within [`SETTLE`] of
    /// now are not remembered.
    pub fn next_run(&self) {
        if let Some(store) = &self.store {
            store.settled.store(settled_before(SystemTime::now()), Ordering::Relaxed);
            store.refresh_root_fd();
        }
    }

    /// Read the store now rather than at the first lookup, so the read can
    /// overlap other work.
    pub fn load(&self) {
        if let Some(store) = &self.store {
            store.tables();
        }
    }

    /// A store that is never read or written.
    pub fn disabled() -> Self {
        Self { store: None }
    }

    pub fn is_enabled(&self) -> bool {
        self.store.is_some()
    }

    /// The store file, if the cache is enabled.
    pub fn path(&self) -> Option<&Path> {
        self.store.as_ref().map(|store| store.path.as_path())
    }

    /// The lookup key of `content` at `rel` in `mode`. A disabled cache skips
    /// the hashing and returns an all-zero key.
    pub fn key(&self, mode: Mode, rel: &str, content: &[u8]) -> Key {
        let Some(store) = &self.store else {
            return Key([0; 32]);
        };

        let mut hasher = store.key_prefix[usize::from(mode_byte(mode))].clone();

        hasher.update(&(rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(content);

        Key(*hasher.finalize().as_bytes())
    }

    /// Look up the file at `path`, known as `rel`. It is opened only when its
    /// stamp does not answer the lookup; a content hit then remembers the
    /// stamp for the next run. Thread-safe.
    pub fn read(&self, mode: Mode, rel: &str, path: &Path) -> io::Result<Lookup> {
        let stamp = self.store.as_ref().and_then(|store| Some((store.path_key(mode, rel), store.stamp_of(rel, path)?)));

        if let Some((path_key, stamp)) = &stamp
            && let Some(outcome) = self.get_stamped(path_key, stamp)
        {
            return Ok(Lookup::Hit(outcome));
        }

        let bytes = fs::read(path)?;
        let fresh = Fresh { key: self.key(mode, rel, &bytes), bytes, mode, stamp };

        match self.get(&fresh.key) {
            Some(outcome) => {
                self.remember(&fresh);

                Ok(Lookup::Hit(outcome))
            }
            None => Ok(Lookup::Miss(fresh)),
        }
    }

    /// Thread-safe.
    pub fn get(&self, key: &Key) -> Option<FileOutcome> {
        let store = self.store.as_ref()?;
        let tables = store.tables();
        let shard = tables.outcomes.shard(key).read().unwrap_or_else(PoisonError::into_inner);
        let slot = shard.get(&key.0)?;
        let outcome = postcard::from_bytes::<wire::Outcome>(slot.encoded.as_bytes(&tables.backing)).ok()?;

        slot.used.store(true, Ordering::Relaxed);

        Some(outcome.into())
    }

    fn get_stamped(&self, path_key: &Key, stamp: &Stamp) -> Option<FileOutcome> {
        let store = self.store.as_ref()?;
        let key = {
            let shard = store.tables().stamps.shard(path_key).read().unwrap_or_else(PoisonError::into_inner);
            let (stored, key) = shard.get(&path_key.0)?;

            (stored == stamp).then_some(*key)?
        };

        self.get(&key)
    }

    /// Store the outcome of a file [`Cache::read`] returned, and remember its
    /// stamp. In check mode an outcome that would change the file is stored
    /// too; failed outcomes never are. Thread-safe.
    pub fn put_fresh(&self, fresh: &Fresh, outcome: &FileOutcome) {
        if outcome.error.is_none() && (!outcome.changed || fresh.mode == Mode::Check) {
            self.insert(fresh.key, outcome);
            self.remember(fresh);
        }
    }

    /// Point the path's stamp at the content key it was read with, unless the
    /// file changed too recently for the stamp to be trusted.
    fn remember(&self, fresh: &Fresh) {
        let (Some(store), Some((path_key, stamp))) = (&self.store, fresh.stamp) else {
            return;
        };

        if stamp.mtime >= store.settled.load(Ordering::Relaxed) {
            return;
        }

        let mut shard = store.tables().stamps.shard(&path_key).write().unwrap_or_else(PoisonError::into_inner);

        if shard.get(&path_key.0) == Some(&(stamp, fresh.key)) {
            return;
        }

        shard.insert(path_key.0, (stamp, fresh.key));
        store.dirty.store(true, Ordering::Relaxed);
    }

    /// Thread-safe. Outcomes that changed the file or failed are ignored.
    pub fn put(&self, key: Key, outcome: &FileOutcome) {
        if !outcome.changed && outcome.error.is_none() {
            self.insert(key, outcome);
        }
    }

    fn insert(&self, key: Key, outcome: &FileOutcome) {
        let Some(store) = &self.store else {
            return;
        };

        let Ok(encoded) = postcard::to_stdvec(&wire::Outcome::from(outcome)) else {
            return;
        };

        let tables = store.tables();
        let mut shard = tables.outcomes.shard(&key).write().unwrap_or_else(PoisonError::into_inner);

        if let Some(slot) = shard.get(&key.0)
            && slot.encoded.as_bytes(&tables.backing) == encoded.as_slice()
        {
            slot.used.store(true, Ordering::Relaxed);

            return;
        }

        shard.insert(key.0, Slot { encoded: Encoded::Owned(encoded.into_boxed_slice()), used: AtomicBool::new(true) });
        store.dirty.store(true, Ordering::Relaxed);
    }

    /// Whether `key` was marked, by this run or an earlier one. Thread-safe.
    pub fn marked(&self, key: &Key) -> bool {
        let Some(store) = &self.store else {
            return false;
        };

        let mut marks = store.tables().marks.lock().unwrap_or_else(PoisonError::into_inner);

        let Some(at) = marks.iter().position(|mark| *mark == key.0) else {
            return false;
        };

        let mark = marks.remove(at);

        marks.push(mark);

        true
    }

    /// Set a mark, forgetting the least recently used one past [`MARKS`].
    /// Thread-safe.
    pub fn mark(&self, key: Key) {
        let Some(store) = &self.store else {
            return;
        };

        if self.marked(&key) {
            return;
        }

        let mut marks = store.tables().marks.lock().unwrap_or_else(PoisonError::into_inner);

        marks.push(key.0);

        let excess = marks.len().saturating_sub(MARKS);

        marks.drain(..excess);
        store.dirty.store(true, Ordering::Relaxed);
    }

    /// Look up a cached `go vet` outcome for `key`. Thread-safe.
    pub fn get_vet(&self, key: &Key) -> Option<Vec<Diagnostic>> {
        let store = self.store.as_ref()?;
        let mut vet = store.tables().vet.lock().unwrap_or_else(PoisonError::into_inner);
        let at = vet.iter().position(|(k, _)| *k == key.0)?;
        let entry = vet.remove(at);
        let diagnostics = if entry.1.is_empty() {
            Vec::new()
        } else {
            let decoded = postcard::from_bytes::<Vec<wire::Finding>>(&entry.1).ok()?;

            decoded.into_iter().map(Diagnostic::from).collect()
        };

        vet.push(entry);

        Some(diagnostics)
    }

    /// Store a settled `go vet` outcome for `key`, keeping at most [`MARKS`]
    /// most recently used entries. Thread-safe.
    pub fn put_vet(&self, key: Key, diagnostics: &[Diagnostic]) {
        let Some(store) = &self.store else {
            return;
        };

        let encoded: Box<[u8]> = if diagnostics.is_empty() {
            Box::new([])
        } else {
            let findings: Vec<wire::Finding> = diagnostics.iter().map(wire::Finding::from).collect();
            let Ok(bytes) = postcard::to_stdvec(&findings) else {
                return;
            };

            bytes.into_boxed_slice()
        };

        let mut vet = store.tables().vet.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(at) = vet.iter().position(|(k, _)| *k == key.0) {
            if *vet[at].1 == *encoded {
                let entry = vet.remove(at);

                vet.push(entry);

                return;
            }

            vet.remove(at);
        }

        vet.push((key.0, encoded));

        let excess = vet.len().saturating_sub(MARKS);

        vet.drain(..excess);
        store.dirty.store(true, Ordering::Relaxed);
    }

    /// Persist what changed since the store was read or last flushed. When
    /// the store has grown past its budget, the entries no run used since the
    /// last flush are dropped, here and on disk.
    pub fn flush(&self) -> io::Result<()> {
        self.flush_with_budget(BUDGET)
    }

    fn flush_with_budget(&self, budget: usize) -> io::Result<()> {
        let Some(store) = &self.store else {
            return Ok(());
        };

        let (Some(tables), true) = (store.tables.get(), store.dirty.swap(false, Ordering::Relaxed)) else {
            return Ok(());
        };

        tables.prune(budget);

        let written = tables.encode().and_then(|bytes| write_atomic(&store.path, &bytes));

        if written.is_err() {
            store.dirty.store(true, Ordering::Relaxed);
        }

        written
    }
}

impl Store {
    fn tables(&self) -> &Tables {
        self.tables.get_or_init(|| Tables::load(&self.path))
    }

    /// The key a path's stamp is stored under.
    fn path_key(&self, mode: Mode, rel: &str) -> Key {
        let mut hasher = self.path_prefix[usize::from(mode_byte(mode))].clone();

        hasher.update(&(rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());

        Key(*hasher.finalize().as_bytes())
    }

    #[cfg(unix)]
    fn refresh_root_fd(&self) {
        use std::os::unix::fs::MetadataExt;

        let current = fs::metadata(&self.root).ok().map(|meta| (meta.dev(), meta.ino()));
        let same = {
            let guard = self.root_fd.read().unwrap_or_else(PoisonError::into_inner);

            matches!((&*guard, current), (Some((dev, ino, _)), Some((cdev, cino))) if *dev == cdev && *ino == cino)
        };

        if !same {
            *self.root_fd.write().unwrap_or_else(PoisonError::into_inner) = open_root_dir(&self.root);
        }
    }

    #[cfg(not(unix))]
    #[allow(clippy::unused_self)]
    fn refresh_root_fd(&self) {}

    fn stamp_of(&self, rel: &str, path: &Path) -> Option<Stamp> {
        #[cfg(unix)]
        if !rel.is_empty() && !Path::new(rel).is_absolute() && path.strip_prefix(&self.root).is_ok_and(|tail| tail == Path::new(rel)) {
            let guard = self.root_fd.read().unwrap_or_else(PoisonError::into_inner);

            if let Some((_, _, dir_fd)) = guard.as_ref() {
                return Stamp::of_at(dir_fd, rel);
            }
        }

        Stamp::of(path)
    }
}

impl Tables {
    /// Past `budget` entries, drop the ones no run used since the last
    /// flush, and the stamps that point at them. Every entry then starts
    /// unused again.
    fn prune(&self, budget: usize) {
        let over = self.outcomes.0.iter().map(|shard| read(shard).len()).sum::<usize>() > budget;

        for shard in &self.outcomes.0 {
            let mut shard = shard.write().unwrap_or_else(PoisonError::into_inner);

            if over {
                shard.retain(|_, slot| slot.used.load(Ordering::Relaxed));
            }

            for slot in shard.values() {
                slot.used.store(false, Ordering::Relaxed);
            }
        }

        if over {
            for shard in &self.stamps.0 {
                shard.write().unwrap_or_else(PoisonError::into_inner).retain(|_, (_, key)| {
                    let outcomes = read(self.outcomes.shard(key));

                    outcomes.contains_key(&key.0)
                });
            }
        }
    }

    /// The store file's bytes, sorted so equal stores encode equally.
    fn encode(&self) -> io::Result<Vec<u8>> {
        let outcomes: Vec<_> = self.outcomes.0.iter().map(read).collect();
        let mut entries: Vec<([u8; 32], &[u8])> =
            outcomes.iter().flat_map(|shard| shard.iter().map(|(key, slot)| (*key, slot.encoded.as_bytes(&self.backing)))).collect();

        entries.sort_unstable_by_key(|entry| entry.0);

        let mut stamps: Vec<([u8; 32], Stamp, [u8; 32])> =
            self.stamps.0.iter().flat_map(|shard| read(shard).iter().map(|(path_key, (stamp, key))| (*path_key, *stamp, key.0)).collect::<Vec<_>>()).collect();

        stamps.sort_unstable_by_key(|entry| entry.0);

        let marks = self.marks.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let vet_guard = self.vet.lock().unwrap_or_else(PoisonError::into_inner);
        let vet: Vec<([u8; 32], &[u8])> = vet_guard.iter().map(|(key, bytes)| (*key, &**bytes)).collect();
        let stored = Stored { version: fmtkit_core::VERSION, entries, stamps, marks, vet };
        let mut bytes = MAGIC.to_vec();

        bytes.extend(postcard::to_stdvec(&stored).map_err(io::Error::other)?);

        Ok(bytes)
    }

    /// Read a store file. A missing, foreign, corrupt, or other-version file
    /// reads as empty.
    fn load(path: &Path) -> Self {
        let mut tables = Self { backing: Vec::new(), outcomes: Shards::empty(), stamps: Shards::empty(), marks: Mutex::default(), vet: Mutex::default() };

        let Ok(bytes) = fs::read(path) else {
            return tables;
        };

        let Some(body) = bytes.strip_prefix(MAGIC) else {
            return tables;
        };

        let Ok(stored) = postcard::from_bytes::<Stored>(body) else {
            return tables;
        };

        if stored.version != fmtkit_core::VERSION {
            return tables;
        }

        tables.outcomes.reserve(stored.entries.len() / SHARDS + 16);
        tables.stamps.reserve(stored.stamps.len() / SHARDS + 16);

        let base = bytes.as_ptr().addr();
        let mut used_backing = false;

        for (key, encoded) in stored.entries {
            let start = encoded.as_ptr().addr().saturating_sub(base);
            let end = start + encoded.len();
            let slot_encoded = if end <= bytes.len()
                && let (Ok(s), Ok(e)) = (u32::try_from(start), u32::try_from(end))
            {
                used_backing = true;
                Encoded::Slice(s, e)
            } else {
                Encoded::Owned(encoded.into())
            };

            tables.outcomes.insert(key, Slot { encoded: slot_encoded, used: AtomicBool::new(false) });
        }

        for (path_key, stamp, key) in stored.stamps {
            tables.stamps.insert(path_key, (stamp, Key(key)));
        }

        *tables.marks.get_mut().unwrap_or_else(PoisonError::into_inner) = stored.marks;
        *tables.vet.get_mut().unwrap_or_else(PoisonError::into_inner) = stored.vet.into_iter().map(|(k, b)| (k, b.into())).collect();

        if used_backing {
            tables.backing = bytes;
        }

        tables
    }
}

impl<V> Shards<V> {
    fn empty() -> Self {
        Self(std::array::from_fn(|_| RwLock::default()))
    }

    fn reserve(&mut self, per_shard: usize) {
        for shard in &mut self.0 {
            shard.get_mut().unwrap_or_else(PoisonError::into_inner).reserve(per_shard);
        }
    }

    fn insert(&mut self, key: [u8; 32], value: V) {
        self.0[index(&Key(key))].get_mut().unwrap_or_else(PoisonError::into_inner).insert(key, value);
    }

    fn shard(&self, key: &Key) -> &RwLock<FxHashMap<[u8; 32], V>> {
        &self.0[index(key)]
    }
}

#[cfg(unix)]
fn open_root_dir(root: &Path) -> Option<(u64, u64, std::os::fd::OwnedFd)> {
    use rustix::fs::{Mode as FsMode, OFlags, fstat, open};

    let fd = open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, FsMode::empty()).ok()?;
    let stat = fstat(&fd).ok()?;

    #[allow(clippy::useless_conversion)]
    let (dev, ino) = (u64::try_from(stat.st_dev).ok()?, u64::try_from(stat.st_ino).ok()?);

    Some((dev, ino, fd))
}

impl Stamp {
    /// The stamp of the regular file at `rel` under `dir_fd` using `fstatat`
    /// so warm lookups skip resolving the repository root prefix on every file.
    #[cfg(unix)]
    #[allow(clippy::useless_conversion)]
    fn of_at(dir_fd: &std::os::fd::OwnedFd, rel: &str) -> Option<Self> {
        use rustix::fs::{AtFlags, FileType, statat};

        let stat = statat(dir_fd, rel, AtFlags::empty()).ok()?;

        (FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile).then(|| {
            let mod_secs = i64::try_from(stat.st_mtime).unwrap_or(0);
            let mod_nanos = i64::try_from(stat.st_mtime_nsec).unwrap_or(0);
            let chg_secs = i64::try_from(stat.st_ctime).unwrap_or(0);
            let chg_nanos = i64::try_from(stat.st_ctime_nsec).unwrap_or(0);

            Self {
                dev: u64::try_from(stat.st_dev).unwrap_or(0),
                ino: u64::try_from(stat.st_ino).unwrap_or(0),
                size: u64::try_from(stat.st_size).unwrap_or(0),
                mtime: mod_secs.saturating_mul(1_000_000_000).saturating_add(mod_nanos),
                ctime: chg_secs.saturating_mul(1_000_000_000).saturating_add(chg_nanos),
            }
        })
    }

    /// The stamp of the regular file at `path`, or `None` when it cannot be
    /// read or the platform has no inode numbers.
    #[cfg(unix)]
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let meta = fs::metadata(path).ok()?;

        meta.is_file().then(|| Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()),
            ctime: meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec()),
        })
    }

    #[cfg(not(unix))]
    fn of(_path: &Path) -> Option<Self> {
        None
    }
}

fn mode_byte(mode: Mode) -> u8 {
    match mode {
        Mode::Format => 0,
        Mode::Check => 1,
    }
}

fn read<V>(shard: &RwLock<V>) -> std::sync::RwLockReadGuard<'_, V> {
    shard.read().unwrap_or_else(PoisonError::into_inner)
}

/// Nanoseconds since the epoch at [`SETTLE`] before `now`.
/// The directory that holds the stores: `FMTKIT_CACHE_DIR`, else
/// `<cache dir>/fmtkit/v2`.
pub fn directory() -> Option<PathBuf> {
    std::env::var_os(CACHE_DIR_ENV).filter(|dir| !dir.is_empty()).map(PathBuf::from).or_else(|| dirs::cache_dir().map(|dir| dir.join("fmtkit").join("v2")))
}

/// The socket a `fmtkit serve` for `root` listens on, beside its store. The
/// name is short because a socket path is limited to about a hundred bytes.
pub fn socket(root: &Path) -> Option<PathBuf> {
    directory().map(|dir| dir.join(format!("{}.sock", &name(root)[..16])))
}

/// The store name for `root`: the hash of its canonical path, in hex.
fn name(root: &Path) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex().to_string()
}

fn settled_before(now: SystemTime) -> i64 {
    now.checked_sub(SETTLE).map_or(0, nanos_since_epoch)
}

fn nanos_since_epoch(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| i64::try_from(since.as_nanos()).unwrap_or(i64::MAX))
}

fn index(key: &Key) -> usize {
    usize::from(key.0[0]) % SHARDS
}

/// Write `bytes` to a sibling temporary file, then rename it over `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));

    fs::create_dir_all(dir)?;

    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = fs::File::create(&tmp).and_then(|mut file| file.write_all(bytes)).and_then(|()| fs::rename(&tmp, path));

    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }

    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_unused_entries_past_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/repo");
        let cache = Cache::open_in(dir.path(), root, [0; 32]);
        let keys: Vec<Key> = (0..4u8).map(|n| cache.key(Mode::Check, "a.ts", &[n])).collect();

        for (n, key) in keys.iter().enumerate() {
            cache.put(*key, &FileOutcome::new(format!("{n}.ts"), None));
        }

        cache.flush_with_budget(2).unwrap();

        let cache = Cache::open_in(dir.path(), root, [0; 32]);

        assert!(cache.get(&keys[0]).is_some());

        cache.put(cache.key(Mode::Check, "new.ts", b""), &FileOutcome::new("new.ts", None));
        cache.flush_with_budget(2).unwrap();

        let cache = Cache::open_in(dir.path(), root, [0; 32]);
        let kept: Vec<bool> = keys.iter().map(|key| cache.get(key).is_some()).collect();

        assert_eq!(kept, [true, false, false, false]);
        assert!(cache.get(&cache.key(Mode::Check, "new.ts", b"")).is_some());
    }

    /// Write `content` to `path`, dated an hour ago so its stamp is settled.
    fn settled_file(path: &Path, content: &[u8]) {
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);

        fs::write(path, content).unwrap();
        fs::File::options().write(true).open(path).unwrap().set_modified(hour_ago).unwrap();
    }

    fn miss(cache: &Cache, path: &Path) -> Fresh {
        match cache.read(Mode::Check, "a.ts", path).unwrap() {
            Lookup::Miss(fresh) => fresh,
            Lookup::Hit(_) => panic!("expected a miss"),
        }
    }

    fn stamp_hit(cache: &Cache, path: &Path) -> Option<FileOutcome> {
        let store = cache.store.as_ref().unwrap();

        cache.get_stamped(&store.path_key(Mode::Check, "a.ts"), &Stamp::of(path)?)
    }

    #[test]
    fn settled_stamps_answer_without_reading() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        let store = dir.path().join("store");
        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        settled_file(&file, b"let a = 1;");

        let fresh = miss(&cache, &file);

        assert_eq!(fresh.bytes, b"let a = 1;");
        cache.put_fresh(&fresh, &FileOutcome::new("a.ts", None));
        cache.flush().unwrap();

        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        assert_eq!(stamp_hit(&cache, &file), Some(FileOutcome::new("a.ts", None)));
        assert!(matches!(cache.read(Mode::Check, "a.ts", &file).unwrap(), Lookup::Hit(_)));

        // The same size and modification time, but the change time moved on.
        settled_file(&file, b"let b = 2;");

        assert_eq!(stamp_hit(&cache, &file), None);
        assert_eq!(miss(&cache, &file).bytes, b"let b = 2;");

        // Another configuration never sees this one's stamps.
        assert_eq!(stamp_hit(&Cache::open_in(&store, Path::new("/repo"), [1; 32]), &file), None);
    }

    #[test]
    fn recent_stamps_are_not_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        let store = dir.path().join("store");
        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        fs::write(&file, b"let a = 1;").unwrap();
        cache.put_fresh(&miss(&cache, &file), &FileOutcome::new("a.ts", None));
        cache.flush().unwrap();

        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        assert_eq!(stamp_hit(&cache, &file), None);

        // The content still hits, and the stamp is remembered once settled.
        settled_file(&file, b"let a = 1;");

        assert!(matches!(cache.read(Mode::Check, "a.ts", &file).unwrap(), Lookup::Hit(_)));
        assert!(stamp_hit(&cache, &file).is_some());
    }

    #[test]
    fn stamps_follow_their_outcomes_out_of_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        let store = dir.path().join("store");
        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        settled_file(&file, b"old");
        cache.put_fresh(&miss(&cache, &file), &FileOutcome::new("a.ts", None));
        cache.put(cache.key(Mode::Check, "b.ts", b""), &FileOutcome::new("b.ts", None));
        cache.flush().unwrap();

        // Only b.ts is used, so pruning drops a.ts and the stamp pointing at it.
        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        assert!(cache.get(&cache.key(Mode::Check, "b.ts", b"")).is_some());
        cache.put(cache.key(Mode::Check, "c.ts", b""), &FileOutcome::new("c.ts", None));
        cache.flush_with_budget(1).unwrap();

        let cache = Cache::open_in(&store, Path::new("/repo"), [0; 32]);

        assert!(cache.store.as_ref().unwrap().tables().stamps.0.iter().all(|shard| shard.read().unwrap().is_empty()));
        assert_eq!(stamp_hit(&cache, &file), None);
    }

    #[test]
    fn check_mode_keeps_outcomes_that_would_change_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        let cache = Cache::open_in(&dir.path().join("store"), Path::new("/repo"), [0; 32]);
        let changed = FileOutcome { changed: true, ..FileOutcome::new("a.ts", None) };

        fs::write(&file, b"let  a").unwrap();

        let Lookup::Miss(format) = cache.read(Mode::Format, "a.ts", &file).unwrap() else { panic!("expected a miss") };

        cache.put_fresh(&format, &changed);

        assert_eq!(cache.get(&format.key), None);

        let check = miss(&cache, &file);

        cache.put_fresh(&check, &FileOutcome { error: Some("parse".into()), ..changed.clone() });

        assert_eq!(cache.get(&check.key), None);

        cache.put_fresh(&check, &changed);

        assert_eq!(cache.get(&check.key), Some(changed));
    }

    #[test]
    fn disabled_caches_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");

        fs::write(&file, b"x").unwrap();

        let Lookup::Miss(fresh) = Cache::disabled().read(Mode::Format, "a.ts", &file).unwrap() else { panic!("expected a miss") };

        assert_eq!((fresh.bytes.as_slice(), fresh.key), (b"x".as_slice(), Key([0; 32])));
        assert!(Cache::disabled().read(Mode::Format, "a.ts", &dir.path().join("gone.ts")).is_err());
    }

    #[test]
    fn keeps_the_most_recently_used_marks() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/repo");
        let key = |n: usize| Key(blake3::hash(&n.to_le_bytes()).into());
        let cache = Cache::open_in(dir.path(), root, [0; 32]);

        assert!(!cache.marked(&key(0)));

        for n in 0..MARKS {
            cache.mark(key(n));
        }

        // Using the oldest mark makes the second oldest the one to go.
        assert!(cache.marked(&key(0)));

        cache.mark(key(MARKS));
        cache.flush().unwrap();

        let cache = Cache::open_in(dir.path(), root, [0; 32]);

        assert!(cache.marked(&key(0)));
        assert!(!cache.marked(&key(1)));
        assert!((2..=MARKS).all(|n| cache.marked(&key(n))));
        assert!(!Cache::disabled().marked(&key(0)));

        Cache::disabled().mark(key(0));
    }

    #[test]
    fn under_budget_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/repo");
        let cache = Cache::open_in(dir.path(), root, [0; 32]);
        let old = cache.key(Mode::Format, "old.ts", b"");

        cache.put(old, &FileOutcome::new("old.ts", None));
        cache.flush().unwrap();

        let cache = Cache::open_in(dir.path(), root, [0; 32]);

        cache.put(cache.key(Mode::Format, "new.ts", b""), &FileOutcome::new("new.ts", None));
        cache.flush().unwrap();

        assert!(Cache::open_in(dir.path(), root, [0; 32]).get(&old).is_some());
    }

    #[test]
    fn caches_vet_diagnostics_with_lru_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/repo");
        let key = |n: usize| Key(blake3::hash(&n.to_le_bytes()).into());
        let diag = |n: usize| Diagnostic {
            rule: "vet".into(),
            file: format!("f{n}.go"),
            line: u32::try_from(n + 1).unwrap(),
            column: 2,
            message: format!("msg {n}"),
            severity: fmtkit_core::Severity::Error,
        };
        let cache = Cache::open_in(dir.path(), root, [0; 32]);

        assert_eq!(cache.get_vet(&key(0)), None);

        for n in 0..MARKS {
            cache.put_vet(key(n), &[diag(n)]);
        }

        // Touch entry 0 so entry 1 is evicted when one more is added.
        assert_eq!(cache.get_vet(&key(0)), Some(vec![diag(0)]));

        cache.put_vet(key(MARKS), &[]);
        cache.flush().unwrap();

        let reopened = Cache::open_in(dir.path(), root, [0; 32]);

        assert_eq!(reopened.get_vet(&key(0)), Some(vec![diag(0)]));
        assert_eq!(reopened.get_vet(&key(1)), None);
        assert_eq!(reopened.get_vet(&key(MARKS)), Some(Vec::new()));
        assert_eq!(Cache::disabled().get_vet(&key(0)), None);

        Cache::disabled().put_vet(key(0), &[diag(0)]);
    }

    #[test]
    fn compact_wire_preserves_custom_finding_files_and_score_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::open_in(dir.path(), root.path(), [7; 32]);
        let key = cache.key(Mode::Check, "a.go", b"package a\n");
        let outcome = FileOutcome {
            file: "a.go".into(),
            lang: Some(fmtkit_core::Lang::Go),
            applied: vec!["spacing".into()],
            changed: true,
            violations: vec![
                Diagnostic { rule: "spacing".into(), file: "a.go".into(), line: 1, column: 0, message: "m1".into(), severity: fmtkit_core::Severity::Error },
                Diagnostic {
                    rule: "spacing".into(),
                    file: "other.go".into(),
                    line: 2,
                    column: 1,
                    message: "m2".into(),
                    severity: fmtkit_core::Severity::Warning,
                },
            ],
            lint: vec![Diagnostic {
                rule: "go/line-length".into(),
                file: "a.go".into(),
                line: 3,
                column: 1,
                message: "long".into(),
                severity: fmtkit_core::Severity::Error,
            }],
            complexity: vec![
                fmtkit_core::ComplexityScore { key: "a.go#f".into(), name: "f".into(), line: 1, cyclomatic: 1, cognitive: 0 },
                fmtkit_core::ComplexityScore { key: "custom#g".into(), name: "g".into(), line: 5, cyclomatic: 2, cognitive: 1 },
            ],
            error: None,
        };

        cache.put_fresh(&Fresh { bytes: b"package a\n".to_vec(), key, mode: Mode::Check, stamp: None }, &outcome);
        cache.flush().unwrap();

        let reloaded = Cache::open_in(dir.path(), root.path(), [7; 32]).get(&key).expect("reloaded");

        assert_eq!(reloaded, outcome);
    }
}
