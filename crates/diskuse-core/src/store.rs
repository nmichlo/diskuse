//! Saved scans, one file per scanned root, so `show` can print a result
//! without scanning, and the browser can show one while it scans afresh.
//! A saved scan is never brought up to date ([`crate::watch`] says why).
//! The only module that writes files: inside [`CacheDir`], and the one
//! file [`Tree::save`] is given.
//!
//! A file is a fixed header, then an [rkyv] archive of [`Body`], which
//! `show` reads in place ([`SavedTree`]), then a CRC-32 of all the bytes
//! before it. The format is versioned, with no migrations: a file of another
//! version is ignored, and the next scan replaces it. So is a damaged one.
//! The CRC catches any one flipped bit and all but 1 in 2^32 other damage,
//! and rkyv's checks and [`valid`] keep a file that still passes from making
//! [`Raw`] index out of bounds.
//!
//! ```text
//! magic     b"DUSE"
//! version   u8 = 7
//! flags     u8: bit 0 = scanned with reclaimable sizes, bit 1 = stopped
//! 0         u16, so the archive starts aligned, at byte 8
//! archive   rkyv, of `Body`
//! crc       u32: CRC-32 of every byte before it
//! ```
//!
//! Numbers are little-endian, in the archive too.
//!
//! [rkyv]: https://rkyv.org

use crate::chunks::Chunks;
use crate::read::numbering;
use crate::sys;
use crate::tree::cache::Derived;
use crate::tree::{LargeFile, Links, Raw, Record, Tree};
use rkyv::rancor::{Failure, Fallible};
use rkyv::ser::{Allocator, Writer};
use rkyv::util::AlignedVec;
use rkyv::vec::{ArchivedVec, VecResolver};
use rkyv::with::{ArchiveWith, AsVec, SerializeWith};
use rkyv::{Archive, Place, Serialize};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

const MAGIC: &[u8; 4] = b"DUSE";
const VERSION: u8 = 7;
const RECLAIMABLE: u8 = 1 << 0;
const STOPPED: u8 = 1 << 1;
const HEADER_LEN: usize = 8;

/// The directory saved scans and picks live in, the only place the store
/// writes.
#[derive(Clone)]
pub struct CacheDir(PathBuf);

/// A scan read back by [`CacheDir::load`], or in place by
/// [`SavedFile::check`].
pub struct Saved<T = Tree> {
    pub tree: T,
    /// Scanned with [`crate::ScanOptions::reclaimable`].
    pub reclaimable: bool,
    /// When the scan was saved: the file's modification time.
    pub modified: SystemTime,
}

impl CacheDir {
    /// The directory itself, to leave out of what a live scan follows.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The cache dir at `dir`, as for a test. diskuse itself only uses
    /// [`CacheDir::from_env`].
    pub fn at(dir: PathBuf) -> Self {
        Self(dir)
    }

    /// `$DISKUSE_CACHE_DIR` if set, else `~/Library/Caches/diskuse` on
    /// macOS, and `$XDG_CACHE_HOME/diskuse` or `~/.cache/diskuse`
    /// elsewhere. Not created until a save.
    pub fn from_env() -> io::Result<Self> {
        let var = |k| std::env::var_os(k).filter(|v| !v.is_empty());
        if let Some(dir) = var("DISKUSE_CACHE_DIR") {
            return Ok(Self(dir.into()));
        }
        // the XDG spec says to ignore a relative path
        #[cfg(not(target_os = "macos"))]
        if let Some(xdg) = var("XDG_CACHE_HOME").filter(|v| Path::new(v).is_absolute()) {
            return Ok(Self(Path::new(&xdg).join("diskuse")));
        }
        let home = var("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
        #[cfg(target_os = "macos")]
        return Ok(Self(Path::new(&home).join("Library/Caches/diskuse")));
        #[cfg(not(target_os = "macos"))]
        Ok(Self(Path::new(&home).join(".cache/diskuse")))
    }

    /// Saves `tree`, the scan of `root`, over any earlier save of it, but never
    /// a stopped scan over a complete one: returns whether it was saved.
    pub fn save(&self, root: &Path, tree: &Tree, reclaimable: bool) -> io::Result<bool> {
        let (canonical, stem) = key(root)?;
        let complete = |f: SavedFile| f.check().is_some_and(|s| !s.tree.is_stopped());
        if tree.stopped && self.read(root)?.is_some_and(complete) {
            return Ok(false);
        }
        let bytes = encode(&canonical, tree, reclaimable);
        self.write(&format!("{stem}.scan"), &bytes)?;
        Ok(true)
    }

    /// Saves the paths picked below `root` ([`crate::Browser`]), each
    /// relative to it, over any earlier save of them.
    pub fn save_picks(&self, root: &Path, picks: &[Vec<u8>]) -> io::Result<()> {
        let (_, stem) = key(root)?;
        // a name may hold any byte but NUL
        let bytes: Vec<u8> = picks
            .iter()
            .flat_map(|p| [&p[..], b"\0"].concat())
            .collect();
        self.write(&format!("{stem}.picks"), &bytes)
    }

    /// The paths picked below `root`, as [`CacheDir::save_picks`] saved
    /// them, or none.
    pub fn load_picks(&self, root: &Path) -> io::Result<Vec<Vec<u8>>> {
        let (_, stem) = key(root)?;
        match std::fs::read(self.0.join(format!("{stem}.picks"))) {
            Ok(bytes) => Ok((bytes.split(|&b| b == 0))
                .filter(|p| !p.is_empty())
                .map(<[u8]>::to_vec)
                .collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Writes file `name` in the cache dir, over any earlier one. Readers
    /// see the old file or the new one, never half of one.
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        // owner-only, like the files: they list directory names. The store
        // may create its own cache dir.
        #[allow(clippy::disallowed_methods)]
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.0)?;
        write(&self.0.join(name), bytes)
    }

    /// The saved file of `root`, unchecked: see [`SavedFile::check`].
    /// `None` if there is none.
    pub fn read(&self, root: &Path) -> io::Result<Option<SavedFile>> {
        let (canonical, stem) = key(root)?;
        let file = match File::open(self.0.join(format!("{stem}.scan"))) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(SavedFile {
            modified: file.metadata()?.modified()?,
            // page-aligned, so the archive is read in place
            bytes: sys::map(&file)?,
            canonical,
            root: root.into(),
        }))
    }

    /// The saved scan of `root`, with `root` as the root's name. `None` if
    /// there is none, or it is damaged or of another version.
    pub fn load(&self, root: &Path) -> io::Result<Option<Saved>> {
        let file = self.read(root)?;
        Ok(file.as_ref().and_then(SavedFile::check).map(|s| Saved {
            tree: s.tree.to_tree(),
            reclaimable: s.reclaimable,
            modified: s.modified,
        }))
    }
}

/// Writes the file `path`, owner-only, over any earlier one, by a file
/// beside it renamed over it: readers see the old file or the new one,
/// never half of one.
fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // so two threads can save at once
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{n}.tmp", std::process::id()));
    // the store may write and rename the files it is asked to save
    #[allow(clippy::disallowed_methods)]
    let saved = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if saved.is_err() {
        // the disk is often full when diskuse runs, so leave no
        // partial file behind. The store may delete its own temp file.
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::remove_file(&tmp);
    }
    saved
}

impl Tree {
    /// Saves this scan as the file `path`, over any file there, in the
    /// format the cache dir's are in: for [`Tree::load`], by this version
    /// of diskuse. The root is saved by its real path, so it must still
    /// be there.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let root = std::fs::canonicalize(self.path_at(0))?;
        write(path, &encode(&root, self, !self.private.is_empty()))
    }

    /// The scan [`Tree::save`] wrote to `path`, its root named by its real
    /// path. An [`io::ErrorKind::InvalidData`] error if the file is not
    /// one, is damaged, or is of another version of diskuse.
    pub fn load(path: &Path) -> io::Result<Self> {
        // copied, not mapped: another program may write to a file out of
        // the cache dir
        let mut bytes = AlignedVec::<16>::new();
        bytes.extend_from_reader(&mut File::open(path)?)?;
        let (header, body) = archive(&bytes).ok_or_else(|| {
            let why = "not a scan saved by this version of diskuse";
            io::Error::new(io::ErrorKind::InvalidData, why)
        })?;
        let saved = SavedTree {
            body,
            root: &body.root,
            stopped: header[5] & STOPPED != 0,
            cache: OnceLock::new(),
            numbering: numbering(),
        };
        Ok(saved.to_tree())
    }
}

/// The header and the archive of `bytes`, a saved file. `None` if it is
/// damaged or of another version.
fn archive(bytes: &[u8]) -> Option<(&[u8; HEADER_LEN], &ArchivedBody<'_>)> {
    let (data, crc) = bytes.split_last_chunk::<4>()?;
    let (header, archive) = data.split_first_chunk::<HEADER_LEN>()?;
    if header[..4] != *MAGIC || header[4] != VERSION {
        return None;
    }
    if crc32fast::hash(data) != u32::from_le_bytes(*crc) {
        return None;
    }
    let body = rkyv::access::<ArchivedBody<'_>, Failure>(archive).ok()?;
    valid(body).then_some((header, body))
}

/// A saved file as read by [`CacheDir::read`], to check and read in place.
pub struct SavedFile {
    bytes: memmap2::Mmap,
    canonical: PathBuf,
    /// The root as asked for, the root's name.
    root: PathBuf,
    modified: SystemTime,
}

impl SavedFile {
    /// The scan in the file, read in place. `None` if the file is damaged
    /// or of another version.
    pub fn check(&self) -> Option<Saved<SavedTree<'_>>> {
        let (header, body) = archive(&self.bytes)?;
        // guards against FNV collisions
        if body.root[..] != *self.canonical.as_os_str().as_bytes() {
            return None;
        }
        Some(Saved {
            tree: SavedTree {
                body,
                root: self.root.as_os_str().as_bytes(),
                stopped: header[5] & STOPPED != 0,
                cache: OnceLock::new(),
                numbering: numbering(),
            },
            reclaimable: header[5] & RECLAIMABLE != 0,
            modified: self.modified,
        })
    }
}

/// A saved scan, read in place from its [`SavedFile`].
pub struct SavedTree<'a> {
    body: &'a ArchivedBody<'a>,
    root: &'a [u8],
    stopped: bool,
    cache: OnceLock<Derived>,
    numbering: u32,
}

impl SavedTree<'_> {
    /// An owned copy, which updates can change.
    fn to_tree(&self) -> Tree {
        let body = self.body;
        let names = boxcar::Vec::with_capacity(body.ends.len());
        for id in 0..body.ends.len() {
            names.push(self.raw_name(id as u32).into());
        }
        let n = body.records.len();
        Tree {
            records: (0..n).map(|id| self.record(id as u32)).collect(),
            removed: (body.records.iter())
                .filter(|r| r.flags.to_native() & Record::REMOVED != 0)
                .count(),
            names: Arc::new(names),
            largest: Arc::new(
                (self.largest())
                    .map(|(bytes, dir, name)| LargeFile {
                        bytes,
                        dir,
                        name: name.into(),
                    })
                    .collect(),
            ),
            links: Links::new(),
            private: (body.private.iter()).map(|p| p.to_native()).collect(),
            since: 0,
            stopped: self.stopped,
            cache: OnceLock::new(),
            // the same folders at the same places
            numbering: self.numbering,
        }
    }
}

impl Raw for SavedTree<'_> {
    fn cache(&self) -> &OnceLock<Derived> {
        &self.cache
    }

    fn numbering(&self) -> u32 {
        self.numbering
    }

    fn count(&self) -> usize {
        self.body.records.len()
    }

    fn record(&self, id: u32) -> Record {
        let r = &self.body.records[id as usize];
        Record {
            parent: r.parent.to_native(),
            name: r.name.to_native(),
            flags: r.flags.to_native(),
            errno: r.errno.to_native(),
            ino: r.ino.to_native(),
            own: r.own.to_native(),
        }
    }

    fn own_private(&self, id: u32) -> u64 {
        (self.body.private.get(id as usize)).map_or(0, |p| p.to_native())
    }

    fn has_private(&self) -> bool {
        !self.body.private.is_empty()
    }

    fn raw_name(&self, name: u32) -> &[u8] {
        let ends = &self.body.ends;
        match name as usize {
            0 => self.root,
            id => {
                &self.body.names[ends[id - 1].to_native() as usize..ends[id].to_native() as usize]
            }
        }
    }

    fn largest(&self) -> impl Iterator<Item = (u64, u32, &[u8])> {
        let files = self.body.largest.iter();
        files.map(|f| (f.bytes.to_native(), f.dir.to_native(), &f.name[..]))
    }

    fn is_stopped(&self) -> bool {
        self.stopped
    }
}

/// The archived part of a saved file.
#[derive(rkyv::Archive, rkyv::Serialize)]
struct Body<'a> {
    /// The canonical root.
    #[rkyv(with = AsVec)]
    root: &'a [u8],
    #[rkyv(with = AsVec)]
    records: &'a Chunks<Record>,
    /// Every name but the root's, back to back.
    names: Vec<u8>,
    /// Where each name ends in `names`, by name id. Id 0 is the root's,
    /// which [`SavedFile::check`] sets to the path asked for, so 0.
    ends: Vec<u32>,
    /// In no particular order.
    #[rkyv(with = AsVec)]
    largest: &'a [LargeFile],
    /// [`Raw::own_private`] by record id, empty without reclaimable
    /// sizes.
    #[rkyv(with = AsVec)]
    private: &'a Chunks<u64>,
}

/// As a slice of the same elements, but without a copy of them all.
impl<T: Archive + Copy + Default> ArchiveWith<&Chunks<T>> for AsVec {
    type Archived = ArchivedVec<T::Archived>;
    type Resolver = VecResolver;

    fn resolve_with(all: &&Chunks<T>, resolver: VecResolver, out: Place<Self::Archived>) {
        ArchivedVec::resolve_from_len(all.len(), resolver, out);
    }
}

impl<T, S> SerializeWith<&Chunks<T>, S> for AsVec
where
    T: Copy + Default + Serialize<S>,
    S: Fallible + Allocator + Writer + ?Sized,
{
    fn serialize_with(all: &&Chunks<T>, serializer: &mut S) -> Result<VecResolver, S::Error> {
        let each = (0..all.len()).map(|i| &all[i]);
        ArchivedVec::serialize_from_iter::<T, _, _>(each, serializer)
    }
}

/// The canonical root, as the scan follows a symlinked root, and the stem
/// of its files' names: `<volume id>-<FNV-1a of the canonical root>`. The
/// volume id tells apart disks mounted at the same path.
fn key(root: &Path) -> io::Result<(PathBuf, String)> {
    let canonical = std::fs::canonicalize(root)?;
    let volume = sys::volume_id(&canonical)?;
    let hash = fnv1a(canonical.as_os_str().as_bytes());
    Ok((canonical, format!("{volume:032x}-{hash:016x}")))
}

/// FNV-1a, 64 bit. std's hasher may change between Rust versions, which
/// would orphan every saved scan.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn encode(canonical: &Path, tree: &Tree, reclaimable: bool) -> AlignedVec {
    let mut names = Vec::new();
    let mut ends = Vec::with_capacity(tree.names.count());
    ends.push(0);
    for (_, name) in tree.names.iter().skip(1) {
        names.extend_from_slice(name);
        // each name is stored once, so even a whole disk's take a few MB
        ends.push(u32::try_from(names.len()).expect("over 4 GiB of names"));
    }
    let body = Body {
        root: canonical.as_os_str().as_bytes(),
        records: &tree.records,
        names,
        ends,
        largest: &tree.largest,
        private: &tree.private,
    };
    // a little over the file's length, so it never grows, which would copy
    // it all
    let largest: usize = (tree.largest.iter()).map(|f| 32 + f.name.len()).sum();
    let len = HEADER_LEN
        + size_of_val(body.root)
        + body.records.len() * size_of::<Record>()
        + size_of_val(&body.names[..])
        + size_of_val(&body.ends[..])
        + largest
        + body.private.len() * size_of::<u64>()
        + 256;
    let mut out = AlignedVec::with_capacity(len);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    let flags = [(reclaimable, RECLAIMABLE), (tree.stopped, STOPPED)];
    out.push(flags.iter().filter(|f| f.0).map(|f| f.1).sum());
    out.extend_from_slice(&[0; 2]);
    // the archive's positions count from the file's start, which is
    // aligned, and serializing to memory cannot fail
    let mut out = rkyv::api::high::to_bytes_in::<_, Failure>(&body, out).unwrap();
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Whether every id in `body` is in bounds, parents come before their
/// children, and the root is not removed, as [`Tree`] needs.
fn valid(body: &ArchivedBody<'_>) -> bool {
    let (records, ends) = (&body.records, &body.ends);
    let Some((first, rest)) = records.split_first() else {
        return false;
    };
    let below = |id: u32, len: usize| (id as usize) < len;
    first.parent.to_native() == Record::NO_PARENT
        && first.name == 0
        && first.flags & Record::REMOVED == 0
        && rest.iter().enumerate().all(|(i, r)| {
            // a parent always comes before its children
            (r.parent.to_native() as usize) <= i
                && r.name != 0
                && below(r.name.to_native(), ends.len())
        })
        && ends.first().is_some_and(|&e| e == 0)
        && ends.windows(2).all(|w| w[0] <= w[1])
        && ends
            .last()
            .is_some_and(|&e| e.to_native() as usize == body.names.len())
        && (body.largest.iter()).all(|f| below(f.dir.to_native(), records.len()))
        && (body.private.is_empty() || body.private.len() == records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{ScanOptions, scan};

    /// A file whose root is flagged removed, which no scan saves, is no
    /// saved scan, rather than a tree without a root.
    #[test]
    fn a_saved_scan_with_its_root_removed_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("scan");
        let mut tree = scan(dir.path(), &ScanOptions::default()).unwrap();
        tree.records.at(0).flags |= Record::REMOVED;
        tree.save(&file).unwrap();
        let error = Tree::load(&file).map(|_| ()).map_err(|e| e.kind());
        assert_eq!(error, Err(io::ErrorKind::InvalidData));
    }
}
