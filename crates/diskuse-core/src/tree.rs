//! The scanned tree: one [`Record`] per directory, in a flat array where a
//! child's index is always greater than its parent's. Files are not stored;
//! their bytes are folded into their directory's `own`. Only the
//! [`LARGEST`] largest files are kept, by name.
//!
//! A live update appends the dirs new since, so the order holds, and flags
//! the ones gone [`Record::REMOVED`] rather than moving any record. Once
//! those are half the records, it drops them and numbers the rest again,
//! in order. So a [`FolderId`] is a folder of the tree it came from, and
//! of the later ones that number their folders alike; one that does not
//! refuses it, and [`ReadTree::find`] finds the folder by path.

use crate::chunks::Chunks;
use crate::read::numbering;
use crate::sys;
use hashbrown::HashTable;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::{OsStr, OsString};
use std::hash::{BuildHasher, RandomState};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// How many of the largest files a scan keeps.
pub const LARGEST: usize = 1000;

/// One directory.
#[derive(Clone, Copy, Debug, Default, rkyv::Archive, rkyv::Serialize)]
pub struct Record {
    /// Index of the parent record, [`Record::NO_PARENT`] for the root.
    pub parent: u32,
    /// Id for [`Raw::raw_name`].
    pub name: u32,
    /// [`Record::DENIED`], [`Record::OTHER_DEVICE`], [`Record::REMOVED`] and
    /// [`Record::LINKED`] bits.
    pub flags: u16,
    /// The errno of a [`Record::DENIED`] directory, else 0.
    pub errno: u16,
    /// The low 32 bits of its inode number, which tell a dir from another
    /// that took its name since. In the padding the record had: no bytes
    /// more.
    pub ino: u32,
    /// Allocated bytes of the directory itself plus all its non-directory
    /// entries. Hard links count once per scan.
    pub own: u64,
}

impl Record {
    pub const NO_PARENT: u32 = u32::MAX;
    /// Could not be opened or listed. `own` is the directory's own blocks.
    pub const DENIED: u16 = 1 << 0;
    /// On another device than the root, so not descended into (`du -x`).
    pub const OTHER_DEVICE: u16 = 1 << 1;
    /// Never in a record: some descendant is [`Record::DENIED`], see
    /// [`ReadTree::partial`].
    pub const PARTIAL: u16 = 1 << 2;
    /// Gone since the scan, like everything below it. Its `own` is 0, and
    /// [`ReadTree::children`] leaves it out. No other bit is set.
    pub const REMOVED: u16 = 1 << 3;
    /// Counts some multiply-linked file, so has entries in [`Links`].
    pub const LINKED: u16 = 1 << 4;
}

/// What [`ReadTree`]'s per-folder methods read, computed from the records
/// on first use.
pub(crate) mod cache {
    use crate::chunks::Chunks;

    /// No folder, in `first` and `next`.
    pub const NONE: u32 = u32::MAX;

    /// Kept right by every change to the tree, each walking up from the
    /// folder changed. Computed again only after [`super::Tree::compact`].
    #[derive(Clone, Debug, Default)]
    pub struct Derived {
        /// `own` of each record plus that of all its descendants.
        pub size: Chunks<u64>,
        /// The same sum of [`super::Raw::own_private`], empty without it.
        pub private: Chunks<u64>,
        /// How many folders below each are [`super::Record::DENIED`].
        pub denied: Chunks<u32>,
        /// The first subfolder of each, and the next one in its parent.
        pub first: Chunks<u32>,
        pub next: Chunks<u32>,
    }

    impl Derived {
        pub fn children(&self, id: u32) -> Vec<u32> {
            let mut kids = Vec::new();
            let mut k = self.first[id as usize];
            while k != NONE {
                kids.push(k);
                k = self.next[k as usize];
            }
            kids
        }
    }
}

use cache::Derived;

/// A file of a folder, from [`crate::ReadTree::files`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub name: Box<[u8]>,
    /// Allocated bytes, not the apparent length.
    pub bytes: u64,
    /// Of `bytes`, those not shared with a clone, if asked for, else 0.
    pub private: u64,
}

/// One of the [`LARGEST`] largest files. Ordered by `bytes` first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, rkyv::Archive, rkyv::Serialize)]
pub struct LargeFile {
    /// Allocated bytes, as counted in its directory's `own`.
    pub bytes: u64,
    /// Record id of the directory it is in.
    pub dir: u32,
    pub name: Box<[u8]>,
}

/// Names by id: append-only, so [`Progress`] reads them while a scan adds
/// more.
pub(crate) type Names = Arc<boxcar::Vec<Box<[u8]>>>;

/// The record id of the dir that counts each multiply-linked file, by
/// `(dev, ino)`, so it is counted once, and once again after that dir is
/// listed again.
pub(crate) type Links = HashMap<(u64, u64), u32>;

#[derive(Clone, Debug)]
pub struct Tree {
    pub(crate) records: Chunks<Record>,
    /// How many of them are [`Record::REMOVED`].
    pub(crate) removed: usize,
    /// Name id 0 is the root's, never shared with a directory.
    pub(crate) names: Names,
    /// In no particular order.
    pub(crate) largest: Arc<Vec<LargeFile>>,
    pub(crate) links: Links,
    /// [`Raw::own_private`] by record id, empty unless scanned with
    /// reclaimable sizes, so other scans' records are 8 B smaller.
    pub(crate) private: Chunks<u64>,
    /// The id of the OS's latest change when the scan started, so a live
    /// watch from it sees the changes made while the scan ran. 0 where the
    /// OS keeps no record of changes, and in a saved scan.
    pub(crate) since: u64,
    /// The scan was stopped before it listed every dir.
    pub(crate) stopped: bool,
    /// Kept right by every change to the records, and reset when they are
    /// numbered again.
    pub(crate) cache: OnceLock<Derived>,
    /// Which [`FolderId`]s are of this tree: see [`numbering`].
    pub(crate) numbering: u32,
}

/// What a tree is made of, by record index: what [`ReadTree`] is built
/// on, for this crate alone. Not exported, so only its trees are
/// [`ReadTree`]s. The root is record 0, and a parent's index is always
/// below its children's.
pub trait Raw {
    fn cache(&self) -> &OnceLock<Derived>;

    /// Which [`FolderId`]s are of this tree.
    fn numbering(&self) -> u32;

    /// How many records there are, including [`Record::REMOVED`] ones.
    fn count(&self) -> usize;

    fn record(&self, id: u32) -> Record;

    /// Of record `id`'s `own`, the bytes not shared with a clone elsewhere,
    /// so freed by deleting. 0 unless scanned with reclaimable sizes on
    /// macOS.
    fn own_private(&self, id: u32) -> u64;

    /// Whether it was scanned with reclaimable sizes.
    fn has_private(&self) -> bool;

    /// The name with id `name` ([`Record::name`]). Name 0 is the root's,
    /// the scanned path as given.
    fn raw_name(&self, name: u32) -> &[u8];

    /// The [`LARGEST`] largest files, or all if fewer, in no particular
    /// order, as `(bytes, dir, name)`: see [`LargeFile`].
    fn largest(&self) -> impl Iterator<Item = (u64, u32, &[u8])>;

    /// The scan was stopped before it listed every dir, so sizes are lower
    /// bounds.
    fn is_stopped(&self) -> bool;

    /// The name of folder `id`; for the root, the scanned path as given.
    fn name_at(&self, id: u32) -> &[u8] {
        self.raw_name(self.record(id).name)
    }

    /// The path of folder `id`: the root's, then each name below it.
    fn path_at(&self, id: u32) -> PathBuf {
        OsString::from_vec(dir_path(self, id)).into()
    }

    /// The path of folder `id` below the root: empty for the root.
    fn relative_at(&self, id: u32) -> PathBuf {
        OsString::from_vec(below(self, id)).into()
    }

    /// Allocated bytes of folder `id` and everything below it.
    fn size_at(&self, id: u32) -> u64 {
        derived(self).size[id as usize]
    }

    /// Allocated bytes of folder `id` itself and its files.
    fn own_at(&self, id: u32) -> u64 {
        self.record(id).own
    }

    /// Of [`ReadTree::size`], the bytes deleting the folder frees: see
    /// [`Raw::own_private`].
    fn reclaimable_at(&self, id: u32) -> u64 {
        derived(self).private.get(id as usize).unwrap_or(0)
    }

    /// Why folder `id` could not be read (`EACCES`, `EPERM`, `errno N`).
    fn error_at(&self, id: u32) -> Option<String> {
        let r = self.record(id);
        (r.flags & Record::DENIED != 0).then(|| match sys::errno_name(r.errno) {
            Some(name) => name.into(),
            None => format!("errno {}", r.errno),
        })
    }

    /// Something below folder `id` could not be read, so its size is a
    /// lower bound.
    fn partial_at(&self, id: u32) -> bool {
        derived(self).denied[id as usize] > 0
    }

    /// Folder `id` is a mount point, not scanned into (`du -x`).
    fn other_device_at(&self, id: u32) -> bool {
        self.record(id).flags & Record::OTHER_DEVICE != 0
    }

    /// The subfolders of `id`, in no particular order, leaving out
    /// [`Record::REMOVED`] ones.
    fn children_at(&self, id: u32) -> Vec<u32> {
        derived(self).children(id)
    }

    /// The folder at `path`: relative to the root, or absolute and below
    /// it. `.` parts are skipped.
    fn find_index(&self, path: &Path) -> Option<u32> {
        let root = Path::new(OsStr::from_bytes(self.raw_name(0)));
        let below = match path.is_absolute() {
            true => path.strip_prefix(root).ok()?,
            false => path,
        };
        let mut id = 0;
        for part in below.components() {
            let name = match part {
                Component::CurDir => continue,
                Component::Normal(name) => name.as_bytes(),
                _ => return None,
            };
            id = (self.children_at(id).into_iter()).find(|&k| self.name_at(k) == name)?;
        }
        Some(id)
    }

    /// The files of folder `id`, listed from disk now, as the tree keeps
    /// only folder totals: each one's allocated bytes, and with
    /// `reclaimable` of those the ones not shared with a clone (macOS),
    /// else 0. None for a folder on another device, which the scan did not
    /// go into.
    fn files_at(&self, id: u32, reclaimable: bool) -> std::io::Result<Vec<File>> {
        let mut files = Vec::new();
        if self.other_device_at(id) {
            return Ok(files);
        }
        let path = dir_path(self, id);
        let fd = match id {
            // a symlinked root is followed, as the scan does
            0 => sys::open_root(Path::new(OsStr::from_bytes(&path))),
            _ => sys::open_child(
                rustix::fs::CWD,
                &std::ffi::CString::new(path).expect("names hold no NUL"),
            ),
        }?;
        sys::read_dir(&fd, reclaimable, |e| {
            if e.kind != sys::Kind::Dir {
                files.push(File {
                    name: e.name.to_bytes().into(),
                    bytes: e.bytes,
                    private: e.private,
                });
            }
        })?;
        Ok(files)
    }

    /// The `n` largest files, of the [`LARGEST`] kept, as `(path, bytes)`,
    /// largest first, ties by path.
    fn largest_paths(&self, n: usize) -> Vec<(PathBuf, u64)> {
        let mut files: Vec<_> = (self.largest())
            .map(|(bytes, dir, name)| (file_path(self, dir, name), bytes))
            .collect();
        files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        files.truncate(n);
        (files.into_iter())
            .map(|(path, bytes)| (OsString::from_vec(path).into(), bytes))
            .collect()
    }
}

/// The path of folder `id` as bytes, as [`ReadTree::path`].
pub(crate) fn dir_path(tree: &(impl Raw + ?Sized), id: u32) -> Vec<u8> {
    let mut names = Vec::new();
    let mut i = id;
    while i != 0 {
        let r = tree.record(i);
        names.push(tree.raw_name(r.name));
        i = r.parent;
    }
    let mut path = tree.raw_name(0).to_vec();
    for name in names.iter().rev() {
        join(&mut path, name);
    }
    path
}

/// The path of file `name` in folder `dir`, as [`dir_path`].
pub(crate) fn file_path(tree: &(impl Raw + ?Sized), dir: u32, name: &[u8]) -> Vec<u8> {
    let mut path = dir_path(tree, dir);
    join(&mut path, name);
    path
}

fn derived<T: Raw + ?Sized>(tree: &T) -> &Derived {
    tree.cache().get_or_init(|| derive(tree))
}

/// One backwards pass, as children come after parents.
pub(crate) fn derive(tree: &(impl Raw + ?Sized)) -> Derived {
    let n = tree.count();
    let mut sums = Derived {
        size: Chunks::zeroed(n),
        private: Chunks::zeroed(if tree.has_private() { n } else { 0 }),
        denied: Chunks::zeroed(n),
        first: Chunks::build(n, |_| cache::NONE),
        next: Chunks::build(n, |_| cache::NONE),
    };
    for i in (0..n).rev() {
        let r = tree.record(i as u32);
        *sums.size.at(i) += r.own;
        if !sums.private.is_empty() {
            *sums.private.at(i) += tree.own_private(i as u32);
        }
        if i > 0 && r.flags & Record::REMOVED == 0 {
            let p = r.parent as usize;
            *sums.size.at(p) += sums.size[i];
            if !sums.private.is_empty() {
                *sums.private.at(p) += sums.private[i];
            }
            *sums.denied.at(p) += sums.denied[i] + u32::from(r.flags & Record::DENIED != 0);
            *sums.next.at(i) = sums.first[p];
            *sums.first.at(p) = i as u32;
        }
    }
    sums
}

impl Raw for Tree {
    fn cache(&self) -> &OnceLock<Derived> {
        &self.cache
    }

    fn numbering(&self) -> u32 {
        self.numbering
    }

    fn count(&self) -> usize {
        self.records.len()
    }

    fn record(&self, id: u32) -> Record {
        self.records[id as usize]
    }

    fn own_private(&self, id: u32) -> u64 {
        self.private.get(id as usize).unwrap_or(0)
    }

    fn has_private(&self) -> bool {
        !self.private.is_empty()
    }

    fn raw_name(&self, name: u32) -> &[u8] {
        &self.names[name as usize]
    }

    fn largest(&self) -> impl Iterator<Item = (u64, u32, &[u8])> {
        (self.largest.iter()).map(|f| (f.bytes, f.dir, &f.name[..]))
    }

    fn is_stopped(&self) -> bool {
        self.stopped
    }
}

impl Tree {
    /// Whether `id` is [`Record::REMOVED`], as everything below a removed
    /// one is.
    pub(crate) fn gone(&self, id: u32) -> bool {
        self.records[id as usize].flags & Record::REMOVED != 0
    }

    /// A copy for an event, sharing all but the links, which only updates
    /// need.
    pub(crate) fn view(&self) -> Self {
        Self {
            records: self.records.clone(),
            removed: self.removed,
            names: Arc::clone(&self.names),
            largest: Arc::clone(&self.largest),
            links: Links::new(),
            private: self.private.clone(),
            since: self.since,
            stopped: self.stopped,
            cache: self.cache.clone(),
            numbering: self.numbering,
        }
    }

    /// What every change keeps right, computed now if it was not yet.
    fn sums(&mut self) -> &mut Derived {
        derived(self);
        self.cache.get_mut().unwrap()
    }

    /// Adds to the sums of `id` and every folder above it, and to the
    /// denied counts of those above it.
    fn carry(&mut self, id: u32, bytes: i64, private: i64, denied: i32) {
        let Self { records, cache, .. } = self;
        let sums = cache.get_mut().unwrap();
        let mut i = id;
        loop {
            let at = i as usize;
            if bytes != 0 {
                let s = sums.size.at(at);
                *s = s.wrapping_add_signed(bytes);
            }
            if private != 0 {
                let s = sums.private.at(at);
                *s = s.wrapping_add_signed(private);
            }
            if denied != 0 && i != id {
                let s = sums.denied.at(at);
                *s = s.wrapping_add_signed(denied);
            }
            if i == 0 {
                return;
            }
            i = records[at].parent;
        }
    }

    /// Changes what folder `id` itself is, and the sums above it. Returns
    /// by how much its own bytes changed.
    pub(crate) fn set(&mut self, id: u32, flags: u16, errno: u16, own: u64, private: u64) -> i64 {
        self.sums();
        let at = id as usize;
        let was = self.records[at];
        let bytes = own as i64 - was.own as i64;
        let before = self.own_private(id);
        let is_denied = |f: u16| i32::from(f & Record::DENIED != 0);
        if (was.flags, was.errno, was.own) != (flags, errno, own) {
            *self.records.at(at) = Record {
                flags,
                errno,
                own,
                ..was
            };
        }
        let private = if self.private.is_empty() { 0 } else { private };
        if private != before {
            *self.private.at(at) = private;
        }
        let denied = is_denied(flags) - is_denied(was.flags);
        let private = private as i64 - before as i64;
        if bytes != 0 || private != 0 || denied != 0 {
            self.carry(id, bytes, private, denied);
        }
        bytes
    }

    /// Removes the folders `ids`, all subfolders of one and none of them
    /// gone, and everything below them. Returns whether any counted a
    /// multiply-linked file.
    pub(crate) fn remove(&mut self, ids: &[u32]) -> bool {
        let Some(&id) = ids.first() else {
            return false;
        };
        self.sums();
        let sums = self.cache.get().unwrap();
        let (mut bytes, mut private, mut denied) = (0, 0, 0);
        for at in ids.iter().map(|&id| id as usize) {
            bytes += sums.size[at] as i64;
            private += sums.private.get(at).unwrap_or(0) as i64;
            denied += sums.denied[at] + u32::from(self.records[at].flags & Record::DENIED != 0);
        }
        let mut linked = false;
        let mut stack = ids.to_vec();
        while let Some(i) = stack.pop() {
            stack.extend(self.children_at(i));
            let at = i as usize;
            linked |= self.records[at].flags & Record::LINKED != 0;
            let r = self.records.at(at);
            (r.flags, r.errno, r.own) = (Record::REMOVED, 0, 0);
            if !self.private.is_empty() {
                *self.private.at(at) = 0;
            }
            let sums = self.cache.get_mut().unwrap();
            *sums.size.at(at) = 0;
            *sums.denied.at(at) = 0;
            *sums.first.at(at) = cache::NONE;
            if !sums.private.is_empty() {
                *sums.private.at(at) = 0;
            }
            self.removed += 1;
        }
        if id != 0 {
            let parent = self.records[id as usize].parent;
            self.carry(parent, -bytes, -private, 0);
            self.carry_denied(parent, -(denied as i32));
            self.unlink_removed(parent);
        }
        linked
    }

    /// Takes the removed folders out of the list of the subfolders of
    /// `parent`, in one walk however many they are.
    fn unlink_removed(&mut self, parent: u32) {
        let sums = self.cache.get_mut().unwrap();
        let mut last = None;
        let mut k = sums.first[parent as usize];
        while k != cache::NONE {
            let after = sums.next[k as usize];
            if self.records[k as usize].flags & Record::REMOVED == 0 {
                last = Some(k);
            } else {
                match last {
                    None => *sums.first.at(parent as usize) = after,
                    Some(l) => *sums.next.at(l as usize) = after,
                }
            }
            k = after;
        }
    }

    /// Adds to the denied counts of `from` and every folder above it.
    fn carry_denied(&mut self, from: u32, denied: i32) {
        if denied == 0 {
            return;
        }
        let Self { records, cache, .. } = self;
        let sums = cache.get_mut().unwrap();
        let mut i = from;
        loop {
            let s = sums.denied.at(i as usize);
            *s = s.wrapping_add_signed(denied);
            if i == 0 {
                return;
            }
            i = records[i as usize].parent;
        }
    }

    /// Appends `record`, of `private` reclaimable bytes, in its parent's
    /// children and the sums above it.
    pub(crate) fn push(&mut self, record: Record, private: u64) {
        let id = self.records.len() as u32;
        self.sums();
        let mine = if self.private.is_empty() { 0 } else { private };
        if !self.private.is_empty() {
            self.private.push(private);
        }
        self.records.push(record);
        let parent = record.parent as usize;
        let sums = self.cache.get_mut().unwrap();
        sums.size.push(0);
        if !self.private.is_empty() {
            sums.private.push(0);
        }
        sums.denied.push(0);
        sums.first.push(cache::NONE);
        sums.next.push(sums.first[parent]);
        *sums.first.at(parent) = id;
        let denied = i32::from(record.flags & Record::DENIED != 0);
        self.carry(id, record.own as i64, mine as i64, denied);
    }

    /// Drops the links and largest files of removed records.
    pub(crate) fn prune(&mut self, linked: bool) {
        let removed = |id: u32| self.records[id as usize].flags & Record::REMOVED != 0;
        if linked {
            self.links.retain(|_, &mut dir| !removed(dir));
        }
        if self.largest.iter().any(|f| removed(f.dir)) {
            Arc::make_mut(&mut self.largest).retain(|f| !removed(f.dir));
        }
    }

    /// Once removed records are half the tree, drops them and the names
    /// only they used, and numbers the rest again, in order, so a tree
    /// followed for long stays the size of what is on disk. Returns each
    /// old id's new one, `u32::MAX` for those dropped, if it did.
    pub(crate) fn compact(&mut self) -> Option<Vec<u32>> {
        let removed = |r: &Record| r.flags & Record::REMOVED != 0;
        if self.removed * 2 <= self.records.len() {
            return None;
        }
        let mut id = vec![u32::MAX; self.records.len()];
        let mut name = vec![u32::MAX; self.names.count()];
        let names = boxcar::Vec::new();
        names.push(self.names[0].clone());
        name[0] = 0;
        let mut records = Chunks::default();
        let mut private = Chunks::default();
        for (i, r) in self.records.iter().enumerate() {
            if removed(r) {
                continue;
            }
            id[i] = records.len() as u32;
            let n = &mut name[r.name as usize];
            if *n == u32::MAX {
                *n = names.push(self.names[r.name as usize].clone()) as u32;
            }
            records.push(Record {
                parent: match i {
                    0 => Record::NO_PARENT,
                    _ => id[r.parent as usize],
                },
                name: *n,
                ..*r
            });
            if let Some(p) = self.private.get(i) {
                private.push(p);
            }
        }
        for f in Arc::make_mut(&mut self.largest) {
            f.dir = id[f.dir as usize];
        }
        for d in self.links.values_mut() {
            *d = id[*d as usize];
        }
        (self.records, self.private, self.names) = (records, private, Arc::new(names));
        self.removed = 0;
        self.cache = OnceLock::new();
        // the ids before name other folders now
        self.numbering = numbering();
        Some(id)
    }

    /// Appends a name, without looking for an equal one, which would need
    /// a map of every name.
    pub(crate) fn push_name(&mut self, name: &[u8]) -> u32 {
        u32::try_from(self.names.push(name.into())).expect("over 2^32 names")
    }

    /// Adds `files` to the largest files, keeping the [`LARGEST`] largest.
    pub(crate) fn offer(&mut self, files: impl IntoIterator<Item = LargeFile>) {
        let mut files = files.into_iter().peekable();
        if files.peek().is_none() {
            return;
        }
        let largest = Arc::make_mut(&mut self.largest);
        largest.extend(files);
        if largest.len() > LARGEST {
            largest.select_nth_unstable_by(LARGEST, |a, b| b.cmp(a));
            largest.truncate(LARGEST);
        }
    }
}

/// Each `(id, bytes)` of `pairs` at its id, among `len`. Ids at or past
/// `len` are left out.
fn scatter(pairs: impl Iterator<Item = (u32, u64)>, len: usize) -> Chunks<u64> {
    let mut all = Chunks::zeroed(len);
    for (id, bytes) in pairs.filter(|&(id, _)| (id as usize) < len) {
        *all.at(id as usize) = bytes;
    }
    all
}

/// The path of folder `d` below the root: its names joined by `/`, empty
/// for the root.
pub(crate) fn below(tree: &(impl Raw + ?Sized), d: u32) -> Vec<u8> {
    let mut names = Vec::new();
    let mut i = d;
    while i != 0 {
        names.push(tree.name_at(i));
        i = tree.record(i).parent;
    }
    names.reverse();
    names.join(&b'/')
}

/// Appends `name` to `path` after a `/`.
pub(crate) fn join(path: &mut Vec<u8>, name: &[u8]) {
    // `scan /` must not print `//usr`
    if path.last() != Some(&b'/') {
        path.push(b'/');
    }
    path.extend_from_slice(name);
}

/// The write side of a [`Tree`], shared by all scan threads.
pub(crate) struct Builder {
    /// How many records the tree the walk appends to has, 0 for a scan. New
    /// records come after them, so their ids count from it.
    base: usize,
    records: Arc<boxcar::Vec<Record>>,
    /// `(id, bytes)` of [`Raw::own_private`], with reclaimable sizes.
    private: Option<Arc<boxcar::Vec<(u32, u64)>>>,
    names: Names,
    /// The id of each name interned, found by the name's hash and the name
    /// in `names`, so no name is stored twice. Only interning takes the
    /// lock, never reading.
    ids: Mutex<HashTable<u32>>,
    hasher: RandomState,
    pub largest: Arc<Largest>,
    /// Of the tree built: a scan's own, or that of the tree appended to.
    numbering: u32,
}

/// Read access to a tree while [`crate::scan_live`] builds it.
#[derive(Clone)]
pub struct Progress {
    records: Arc<boxcar::Vec<Record>>,
    private: Option<Arc<boxcar::Vec<(u32, u64)>>>,
    names: Names,
    largest: Arc<Largest>,
    numbering: u32,
}

impl Progress {
    /// The tree so far, with the largest files found so far, or `None`
    /// before the root is listed. Directories not yet listed are not in it
    /// yet, so every size is a lower bound.
    pub fn snapshot(&self) -> Option<Tree> {
        // up to the first slot another thread is still writing. A parent
        // is pushed before its children, so every parent is in the prefix.
        let prefix = self.records.iter().enumerate();
        let records: Chunks<Record> = prefix
            .take_while(|&(k, (i, _))| k == i)
            .map(|(_, (_, r))| *r)
            .collect();
        // a file's dir may be past the prefix
        let largest = (self.largest.heap.lock().unwrap().iter())
            .filter(|f| (f.0.dir as usize) < records.len())
            .map(|Reverse(f)| f.clone())
            .collect();
        // only of the records in the prefix
        let private = self.private.as_ref().map_or_else(Chunks::default, |p| {
            scatter(p.iter().map(|(_, &pair)| pair), records.len())
        });
        (!records.is_empty()).then(|| Tree {
            records,
            removed: 0,
            names: Arc::clone(&self.names),
            largest: Arc::new(largest),
            links: Links::new(),
            private,
            since: 0,
            stopped: false,
            cache: OnceLock::new(),
            numbering: self.numbering,
        })
    }
}

/// The largest files seen so far, as a min-heap of at most [`LARGEST`].
#[derive(Default)]
pub(crate) struct Largest {
    heap: Mutex<BinaryHeap<Reverse<LargeFile>>>,
    /// The smallest kept size once the heap is full, else 0. Only larger
    /// files take the lock, so most never do.
    floor: AtomicU64,
}

impl Largest {
    /// A file of at most this many bytes would not be kept. May lag behind
    /// the heap, which only costs an extra [`Largest::offer`].
    pub fn floor(&self) -> u64 {
        self.floor.load(Ordering::Relaxed)
    }

    /// Offers `(bytes, name)` files of directory `dir`, whose record id is
    /// only known after its listing.
    pub fn offer(&self, dir: u32, files: Vec<(u64, Box<[u8]>)>) {
        if files.is_empty() {
            return;
        }
        self.keep(
            files
                .into_iter()
                .map(|(bytes, name)| LargeFile { bytes, dir, name }),
        );
    }

    fn keep(&self, files: impl IntoIterator<Item = LargeFile>) {
        let mut heap = self.heap.lock().unwrap();
        for f in files {
            if heap.len() == LARGEST {
                if f.bytes <= heap.peek().unwrap().0.bytes {
                    continue;
                }
                heap.pop();
            }
            heap.push(Reverse(f));
        }
        if heap.len() == LARGEST {
            self.floor
                .store(heap.peek().unwrap().0.bytes, Ordering::Relaxed);
        }
    }
}

impl Builder {
    /// `root` becomes name id 0, the root's, outside the dedup map so no
    /// directory shares it and a saved scan can drop it. `reclaimable`
    /// keeps [`Raw::own_private`].
    pub fn new(root: &[u8], reclaimable: bool) -> Self {
        let names = boxcar::Vec::new();
        names.push(root.into());
        Self {
            base: 0,
            records: Arc::default(),
            private: reclaimable.then(Arc::default),
            names: Arc::new(names),
            ids: Mutex::default(),
            hasher: RandomState::new(),
            largest: Arc::default(),
            // every snapshot of the scan, and its tree, number alike
            numbering: numbering(),
        }
    }

    /// Appends to `tree` by [`Builder::finish_into`], and adds to its names
    /// at once. Names are not looked up among its own, which would need a
    /// map of every name.
    pub fn append(tree: &mut Tree) -> Self {
        let largest = Largest::default();
        largest.keep(tree.largest.iter().cloned());
        Self {
            base: tree.records.len(),
            records: Arc::default(),
            private: (!tree.private.is_empty()).then(Arc::default),
            names: Arc::clone(&tree.names),
            ids: Mutex::default(),
            hasher: RandomState::new(),
            largest: Arc::new(largest),
            numbering: tree.numbering,
        }
    }

    /// Appends `record`, of `private` reclaimable bytes, and returns its
    /// id.
    pub fn push(&self, record: Record, private: u64) -> u32 {
        let id = self.base + self.records.push(record);
        let id = u32::try_from(id).expect("over 2^32 directories");
        if let Some(p) = &self.private {
            p.push((id, private));
        }
        id
    }

    /// The name id of each name, under one lock.
    pub fn intern<'a>(&self, names: impl Iterator<Item = &'a [u8]>) -> Vec<u32> {
        let mut ids = self.ids.lock().unwrap();
        let named = |id: u32| &self.names[id as usize][..];
        names
            .map(|name| {
                let hash = self.hasher.hash_one(name);
                if let Some(&id) = ids.find(hash, |&id| named(id) == name) {
                    return id;
                }
                // pushed under the lock, so a name is never stored twice
                let id =
                    u32::try_from(self.names.push(name.into())).expect("over 2^32 distinct names");
                ids.insert_unique(hash, id, |&id| self.hasher.hash_one(named(id)));
                id
            })
            .collect()
    }

    pub fn progress(&self) -> Progress {
        Progress {
            records: Arc::clone(&self.records),
            private: self.private.clone(),
            names: Arc::clone(&self.names),
            largest: Arc::clone(&self.largest),
            numbering: self.numbering,
        }
    }

    pub fn finish(self, links: Links, since: u64, stopped: bool) -> Tree {
        // first, so its memory is free for the copy
        drop(self.ids);
        // copies, as a `Progress` may still share them
        let records: Chunks<Record> = self.records.iter().map(|(_, r)| *r).collect();
        let private = self.private.as_ref().map_or_else(Chunks::default, |p| {
            scatter(p.iter().map(|(_, &pair)| pair), records.len())
        });
        Tree {
            private,
            records,
            removed: 0,
            names: self.names,
            // taken, as a `Progress` may still share the heap
            largest: Arc::new(
                std::mem::take(&mut *self.largest.heap.lock().unwrap())
                    .into_iter()
                    .map(|Reverse(f)| f)
                    .collect(),
            ),
            links,
            since,
            stopped,
            cache: OnceLock::new(),
            numbering: self.numbering,
        }
    }

    /// Adds what an appending walk found to `tree`.
    pub fn finish_into(self, tree: &mut Tree, links: Links, stopped: bool) {
        let mut private = vec![0; self.records.count()];
        for (_, &(id, bytes)) in self.private.iter().flat_map(|p| p.iter()) {
            private[id as usize - self.base] = bytes;
        }
        for (i, r) in self.records.iter() {
            tree.push(*r, private[i]);
        }
        tree.largest = Arc::new(
            std::mem::take(&mut *self.largest.heap.lock().unwrap())
                .into_iter()
                .map(|Reverse(f)| f)
                .collect(),
        );
        tree.links = links;
        tree.stopped |= stopped;
    }
}
