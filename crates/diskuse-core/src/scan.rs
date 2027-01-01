//! The parallel walk. One rayon task per directory, never recursion, so deep
//! trees cannot overflow the stack. Every open is relative to the parent's
//! fd, so trees deeper than PATH_MAX work.
//!
//! [`Tree::apply`] lists changed dirs again with the same reader, and scans
//! the subdirectories new in them with the same walk, appending to the
//! tree.

use crate::sys::{self, DirStat, Kind};
use crate::tree::{Builder, LargeFile, Links, Progress, Raw, Record, Tree};
use crate::watch::Changes;
use rayon::ThreadPool;
use rustix::fd::{AsFd, OwnedFd};
use rustix::io::Errno;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, io};

/// Start from [`ScanOptions::default`] and set what differs, as more
/// options may come.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ScanOptions {
    /// Worker threads. `None` starts with 4 and adds threads, up to the
    /// number of cores, while they wait on the disk.
    pub threads: Option<NonZeroUsize>,
    /// Also measure [`crate::ReadTree::reclaimable`]. Only the macOS reader
    /// can see clones; the portable reader leaves it 0.
    pub reclaimable: bool,
    pub reader: Reader,
    /// Stops the scan before it is done, as when the user quits.
    pub stop: Stop,
}

/// Asked before each directory below the root a scan lists, from any scan
/// thread: `true` leaves it out, with everything below it, as when the user
/// quits. The tree is then [`crate::ReadTree::stopped`]. Never stops by default.
#[derive(Clone, Default)]
pub struct Stop(Option<Arc<dyn Fn() -> bool + Send + Sync>>);

impl Stop {
    pub fn new(stop: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(stop)))
    }

    fn now(&self) -> bool {
        self.0.as_ref().is_some_and(|stop| stop())
    }
}

impl fmt::Debug for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Stop")
    }
}

/// Which directory reader lists entries. Used by the differential test and
/// benchmarks; users want [`Reader::Auto`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reader {
    /// The fastest reader for the OS (`getattrlistbulk` on macOS).
    #[default]
    Auto,
    /// `readdir` plus one `lstat` per entry, on every OS.
    Portable,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum ScanError {
    /// The root could not be opened as a directory.
    Root(io::Error),
    ThreadPool(rayon::ThreadPoolBuildError),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root(e) => e.fmt(f),
            Self::ThreadPool(e) => write!(f, "cannot start threads: {e}"),
        }
    }
}

impl std::error::Error for ScanError {}

/// Why [`Tree::apply`] could not bring a tree up to date.
#[derive(Debug)]
pub(crate) enum ApplyError {
    /// The changes reach the root: only a full scan can.
    FullScan,
    Scan(ScanError),
}

/// What changed on disk: each folder whose own bytes changed, and each
/// folder that appeared or went, with its whole size, by path, summed per
/// path. `None` if nothing did, not even a folder of 0 bytes.
pub(crate) type Deltas = Option<Vec<(PathBuf, i64)>>;

/// The changes of one [`Tree::apply`], as they are made.
#[derive(Default)]
struct Log {
    changes: Vec<(PathBuf, i64)>,
    /// A folder removed counted some multiply-linked file.
    linked: bool,
}

impl Log {
    fn add(&mut self, path: PathBuf, by: i64) {
        self.changes.push((path, by));
    }

    fn deltas(self) -> Deltas {
        let mut out = self.changes;
        if out.is_empty() {
            return None;
        }
        // a dir listed afresh goes and comes back, at one path
        out.sort();
        out.dedup_by(|b, a| {
            let same = a.0 == b.0;
            if same {
                a.1 += b.1;
            }
            same
        });
        out.retain(|&(_, d)| d != 0);
        Some(out)
    }
}

/// [`Record::LINKED`] for a folder that counts `claimed`.
fn linked(claimed: &[(u64, u64)]) -> u16 {
    match claimed.is_empty() {
        true => 0,
        false => Record::LINKED,
    }
}

/// What [`Tree::apply`] did.
#[derive(Debug, Default)]
pub(crate) struct Applied {
    pub deltas: Deltas,
    /// The ids from this one on are folders new to the tree.
    pub new: u32,
    /// Each old id's new one, `u32::MAX` for a folder gone, if the ids
    /// were numbered again ([`Tree::compact`]).
    pub moved: Option<Vec<u32>>,
}

/// Scans `root` without crossing devices or mount points, or following
/// symlinks.
///
/// Also changes two process-wide settings: it raises the soft open-file
/// limit, since the walk holds many directory fds open at once, and on macOS
/// it stops iCloud placeholder files from downloading.
pub fn scan(root: &Path, opts: &ScanOptions) -> Result<Tree, ScanError> {
    let pool = Pool::new(opts).map_err(ScanError::ThreadPool)?;
    walk_root(&pool, root, opts, false, |_| {})
}

/// [`scan`], first handing `progress` a [`Progress`] that reads the tree
/// while it is built, from any thread. The tree can be watched from when
/// the scan started ([`Tree::since`]).
pub fn scan_live(
    root: &Path,
    opts: &ScanOptions,
    progress: impl FnOnce(Progress),
) -> Result<Tree, ScanError> {
    let pool = Pool::new(opts).map_err(ScanError::ThreadPool)?;
    walk_root(&pool, root, opts, true, progress)
}

/// [`scan_live`] on the threads of `pool`, taking the OS's event id to
/// watch from only if `watch`, as that loads the frameworks for it on
/// macOS.
pub(crate) fn walk_root(
    pool: &Pool,
    root: &Path,
    opts: &ScanOptions,
    watch: bool,
    progress: impl FnOnce(Progress),
) -> Result<Tree, ScanError> {
    sys::raise_fd_limit();
    sys::keep_placeholders_remote();
    let fd = sys::open_root(root).map_err(|e| ScanError::Root(e.into()))?;
    let st = sys::dir_stat(fd.as_fd()).map_err(|e| ScanError::Root(e.into()))?;
    let lister = lister(&fd, opts).map_err(|e| ScanError::Root(e.into()))?;
    // taken first, so a watch from here also sees the changes made while
    // the walk runs
    let since = if watch { sys::event_id() } else { 0 };
    let gate = pool.gate();
    let tree = Builder::new(root.as_os_str().as_bytes(), opts.reclaimable);
    let walk = Walk::new(tree, Links::new(), st.dev, lister, opts.stop.clone(), gate);
    let own = Own::of(&st, opts.reclaimable);
    progress(walk.tree.progress());
    walk.run(&pool.threads, |s| {
        walk.list(s, fd, Record::NO_PARENT, 0, st.ino, own);
    });
    Ok(walk.finish(since, false))
}

/// The [`sys::Lister`] `opts` ask for, of the filesystem of `fd`.
fn lister(fd: &OwnedFd, opts: &ScanOptions) -> rustix::io::Result<sys::Lister> {
    match opts.reader {
        Reader::Auto => sys::Lister::of(fd.as_fd(), opts.reclaimable),
        Reader::Portable => Ok(sys::Lister::PORTABLE),
    }
}

/// The threads walks run on: `--threads` of them, or one per core, of
/// which a [`Gate`] lets only some list dirs at once. A live scan keeps
/// one for its scans and its updates, rather than starting threads for
/// each.
pub(crate) struct Pool {
    threads: ThreadPool,
    /// `--threads`, if given.
    fixed: Option<usize>,
}

impl Pool {
    pub fn new(opts: &ScanOptions) -> Result<Self, rayon::ThreadPoolBuildError> {
        let fixed = opts.threads.map(NonZeroUsize::get);
        let n = fixed.unwrap_or_else(cores);
        let threads = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
        Ok(Self { threads, fixed })
    }

    /// The gate of one walk on these threads.
    fn gate(&self) -> Gate {
        match self.fixed {
            Some(n) => Gate::fixed(n),
            None => Gate::adaptive(cores()),
        }
    }
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

/// How many of the pool's threads list dirs at once: those with an index
/// below `limit`. The others hand back any dir they take and wait.
///
/// The best number depends on the tree. Listing a dir is ~98% kernel time,
/// and past ~4 threads they mostly contend for kernel locks: on a 10-core
/// M4, a cached tree of 4k dirs took 0.41 s with 4 threads and 0.66 s with
/// 8, and one of 1M dirs 11 s and 17 s. But a tree that waits on the disk
/// needs more threads to hide the waits: a home dir of 1.3M dirs took 40 s
/// with 4 and 26 s with 8. So an adaptive gate starts at 4 and moves by how
/// busy its threads keep the CPU, see [`Gate::tune`].
struct Gate {
    limit: AtomicUsize,
    /// `Some((min, max))` of the limit when it adapts.
    range: Option<(usize, usize)>,
    /// Dirs spawned and not yet visited. Waiting threads stop waiting at 0,
    /// when the walk is done.
    pending: AtomicUsize,
    /// Whether the walk is done, for the thread that tunes the limit.
    done: Mutex<bool>,
    wake: Condvar,
}

/// How often an adaptive [`Gate`] measures the CPU time and moves its
/// limit. Long enough to list hundreds of dirs, so a measure is not noise,
/// and short enough to reach every core within a second of a large scan.
const TICK: Duration = Duration::from_millis(100);

/// The share of a tick the admitted threads spend on the CPU, under which
/// they wait on the disk, so more threads hide the waits. With 4 threads,
/// a cached tree keeps them 60-95% busy (contended kernel locks spin on the
/// CPU), and a home dir partly on the disk 30-40%.
const IDLE: f64 = 0.5;

/// The share over which the admitted threads are not waiting on the disk,
/// so fewer do the same work with less lock contention.
const BUSY: f64 = 0.75;

impl Gate {
    fn fixed(n: usize) -> Self {
        Self::new(n, None)
    }

    /// Starts at 4 rather than the performance cores: every Apple silicon
    /// Mac has at least 4, and the kernel locks, not the core kind, limit a
    /// cached walk. More than `cores` was slower: 39 s against 31 s on the
    /// home dir with 20.
    fn adaptive(cores: usize) -> Self {
        let first = cores.min(4);
        Self::new(first, Some((first, cores)))
    }

    fn new(limit: usize, range: Option<(usize, usize)>) -> Self {
        Self {
            limit: AtomicUsize::new(limit),
            range,
            pending: AtomicUsize::new(0),
            done: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    /// Whether this thread may list a dir now.
    fn admits(&self) -> bool {
        rayon::current_thread_index().is_none_or(|i| i < self.limit.load(Relaxed))
    }

    /// Waits until this thread is admitted, or the walk is done.
    fn wait(&self) {
        let i = rayon::current_thread_index().unwrap_or(0);
        let mut done = self.done.lock().unwrap();
        while i >= self.limit.load(Relaxed) && self.pending.load(Relaxed) > 0 {
            done = self.wake.wait(done).unwrap();
        }
    }

    /// One spawned dir visited.
    fn visited(&self) {
        if self.pending.fetch_sub(1, Relaxed) == 1 {
            // under the lock, so no waiter checks and then misses it
            let _done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
            self.wake.notify_all();
        }
    }

    /// Moves the limit every [`TICK`] until the walk is done, by how busy
    /// the admitted threads kept the CPU, while dirs wait for them: twice
    /// as many while under half of [`IDLE`] were, one more while under
    /// [`IDLE`]; one fewer while over [`BUSY`]. Doubling reaches every core
    /// in two ticks on a tree mostly on the disk: on an 8 GB M2 a 410k-file
    /// tree took 0.82 s adding one at a time, 0.73 s doubling, 0.65 s with
    /// 8 threads from the start.
    fn tune(&self, (min, max): (usize, usize)) {
        let mut done = self.done.lock().unwrap();
        let (mut at, mut used) = (Instant::now(), sys::cpu_time());
        loop {
            done = self.wake.wait_timeout(done, TICK).unwrap().0;
            if *done {
                return;
            }
            let (now, cpu) = (Instant::now(), sys::cpu_time());
            let limit = self.limit.load(Relaxed);
            let busy = (cpu - used).as_secs_f64() / (now - at).as_secs_f64() / limit as f64;
            (at, used) = (now, cpu);
            let queued = self.pending.load(Relaxed) > limit;
            let next = if busy < IDLE / 2.0 && queued {
                // mostly waiting on the disk: more threads hide the waits
                limit * 2
            } else if busy < IDLE && queued {
                limit + 1
            } else if busy > BUSY {
                limit - 1
            } else {
                limit
            }
            .clamp(min, max);
            if next != limit {
                self.limit.store(next, Relaxed);
                self.wake.notify_all();
            }
        }
    }
}

/// Runs its closure when dropped, so also when the code after it panics.
struct Defer<F: FnMut()>(F);

impl<F: FnMut()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

struct Walk {
    tree: Builder,
    /// Moved in from the tree the walk adds to, if any.
    links: Mutex<Links>,
    root_dev: u64,
    /// Of the root's filesystem, so of every dir the walk lists.
    lister: sys::Lister,
    stop: Stop,
    /// Some dir was left out for [`Walk::stop`].
    stopped: AtomicBool,
    gate: Gate,
}

/// [`Record::own`] and [`Raw::own_private`], summed together.
#[derive(Clone, Copy)]
struct Own {
    bytes: u64,
    private: u64,
}

impl Own {
    /// The own blocks of a dir, which are never shared with a clone.
    fn of(st: &DirStat, reclaimable: bool) -> Self {
        Self {
            bytes: st.bytes,
            private: if reclaimable { st.bytes } else { 0 },
        }
    }
}

/// A subdirectory seen while listing its parent.
struct Child {
    name: CString,
    /// The subdirectory's own allocated bytes, from the parent's listing.
    own: Own,
    dev: u64,
    ino: u64,
    mount: bool,
}

/// What listing one dir found.
struct Listing {
    /// The dir's own blocks plus its files'.
    own: Own,
    kids: Vec<Child>,
    /// Candidates for the largest files, `(bytes, name)`.
    files: Vec<(u64, Box<[u8]>)>,
    /// The multiply-linked files it counts, held until it has an id.
    claimed: Vec<(u64, u64)>,
    /// Why the listing stopped short, if it did.
    denied: Option<Errno>,
}

impl Walk {
    /// A walk that builds `tree`, adding to `links`.
    fn new(
        tree: Builder,
        links: Links,
        root_dev: u64,
        lister: sys::Lister,
        stop: Stop,
        gate: Gate,
    ) -> Self {
        Self {
            tree,
            links: Mutex::new(links),
            root_dev,
            lister,
            stop,
            stopped: AtomicBool::new(false),
            gate,
        }
    }

    /// Runs `op` and every task it spawns on `pool`, tuning the gate
    /// meanwhile if it adapts.
    fn run<'s>(&'s self, pool: &ThreadPool, op: impl FnOnce(&rayon::Scope<'s>) + Send) {
        std::thread::scope(|t| {
            if let Some(range) = self.gate.range {
                t.spawn(move || self.gate.tune(range));
            }
            let _done = Defer(|| {
                let done = self.gate.done.lock();
                *done.unwrap_or_else(PoisonError::into_inner) = true;
                self.gate.wake.notify_all();
            });
            pool.scope(op);
        });
    }

    /// Spawns a visit of each of `kids`, with its name id, subdirectories
    /// of dir `parent` open as `fd`.
    fn spawn<'s>(
        &'s self,
        s: &rayon::Scope<'s>,
        fd: Arc<OwnedFd>,
        parent: u32,
        kids: Vec<(Child, u32)>,
    ) {
        self.gate.pending.fetch_add(kids.len(), Relaxed);
        for (kid, name) in kids {
            let fd = Arc::clone(&fd);
            s.spawn(move |s| self.visit(s, fd, parent, name, kid));
        }
    }

    /// Ends a walk that appended to `tree`.
    fn finish_into(self, tree: &mut Tree) {
        let links = self.links.into_inner().unwrap();
        self.tree
            .finish_into(tree, links, self.stopped.into_inner());
    }

    fn finish(self, since: u64, stopped: bool) -> Tree {
        let links = self.links.into_inner().unwrap();
        let stopped = stopped || self.stopped.into_inner();
        self.tree.finish(links, since, stopped)
    }

    fn visit<'s>(
        &'s self,
        s: &rayon::Scope<'s>,
        parent_fd: Arc<OwnedFd>,
        parent: u32,
        name: u32,
        child: Child,
    ) {
        // handed back for an admitted thread, which steals it
        if !self.gate.admits() {
            s.spawn(move |s| self.visit(s, parent_fd, parent, name, child));
            self.gate.wait();
            return;
        }
        let _visited = Defer(|| self.gate.visited());
        if self.stop.now() {
            self.stopped.store(true, Relaxed);
        } else {
            let opened = sys::open_child(parent_fd.as_fd(), &child.name);
            // release the parent's fd as soon as possible to bound open fds
            drop(parent_fd);
            match opened {
                Ok(fd) => self.list(s, fd, parent, name, child.ino, child.own),
                // like du: a denied directory still counts its own blocks
                Err(e) => {
                    self.deny(parent, name, child.ino, child.own, e, &[]);
                }
            }
        }
    }

    /// Pushes a dir that could not be listed, or only in part, and then
    /// counts `claimed`.
    fn deny(
        &self,
        parent: u32,
        name: u32,
        ino: u64,
        own: Own,
        e: Errno,
        claimed: &[(u64, u64)],
    ) -> u32 {
        let record = Record {
            parent,
            name,
            flags: Record::DENIED | linked(claimed),
            errno: e.raw_os_error() as u16,
            ino: ino as u32,
            own: own.bytes,
        };
        self.tree.push(record, own.private)
    }

    /// Lists the open directory `fd`, whose own blocks are `own`.
    fn read(&self, fd: &OwnedFd, own: Own) -> Listing {
        let mut own = own;
        let mut kids = Vec::new();
        let mut files = Vec::new();
        let mut claimed = Vec::new();
        let on_entry = |e: sys::Entry<'_>| match e.kind {
            Kind::Dir => kids.push(Child {
                name: e.name.to_owned(),
                own: Own {
                    bytes: e.bytes,
                    private: e.private,
                },
                dev: e.dev,
                ino: e.ino,
                mount: e.mount,
            }),
            _ if e.nlink > 1 && !self.claim((e.dev, e.ino), &mut claimed) => {}
            _ => {
                own.bytes += e.bytes;
                own.private += e.private;
                if e.bytes > self.tree.largest.floor() {
                    files.push((e.bytes, e.name.to_bytes().into()));
                }
            }
        };
        let listed = sys::read_dir_with(fd, self.lister, on_entry);
        Listing {
            own,
            kids,
            files,
            claimed,
            denied: listed.err(),
        }
    }

    /// Whether the multiply-linked file `key` is not counted yet. If not,
    /// the dir being listed counts it, and `claimed` collects it for
    /// [`Walk::own`].
    fn claim(&self, key: (u64, u64), claimed: &mut Vec<(u64, u64)>) -> bool {
        match self.links.lock().unwrap().entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(Record::NO_PARENT);
                claimed.push(key);
                true
            }
        }
    }

    /// Records dir `id` of the tree as counting the links it `claimed`.
    fn own(&self, id: u32, claimed: &[(u64, u64)]) {
        if claimed.is_empty() {
            return;
        }
        let mut links = self.links.lock().unwrap();
        for &key in claimed {
            links.insert(key, id);
        }
    }

    /// Lists the open directory `fd`, pushes its record, then spawns a task
    /// per subdirectory.
    fn list<'s>(
        &'s self,
        s: &rayon::Scope<'s>,
        fd: OwnedFd,
        parent: u32,
        name: u32,
        ino: u64,
        own: Own,
    ) {
        let listing = self.read(&fd, own);
        let id = match listing.denied {
            // files listed before the error are counted, so they compete too
            Some(e) => self.deny(parent, name, ino, listing.own, e, &listing.claimed),
            None => {
                let record = Record {
                    parent,
                    name,
                    flags: linked(&listing.claimed),
                    errno: 0,
                    ino: ino as u32,
                    own: listing.own.bytes,
                };
                self.tree.push(record, listing.own.private)
            }
        };
        self.own(id, &listing.claimed);
        self.tree.largest.offer(id, listing.files);
        if listing.denied.is_some() {
            return;
        }
        let kids = listing.kids;
        let ids = self.tree.intern(kids.iter().map(|k| k.name.to_bytes()));
        let mut visit = Vec::with_capacity(kids.len());
        for (kid, name) in kids.into_iter().zip(ids) {
            // like `du -x`: decided from the parent's listing, so a mount
            // point is never opened. The mount flag catches the macOS Data
            // volume, which shares the root's dev.
            if kid.mount || kid.dev != self.root_dev {
                let record = Record {
                    parent: id,
                    name,
                    flags: Record::OTHER_DEVICE,
                    errno: 0,
                    ino: kid.ino as u32,
                    own: 0,
                };
                self.tree.push(record, 0);
            } else {
                visit.push((kid, name));
            }
        }
        self.spawn(s, Arc::new(fd), id, visit);
    }

    /// Scans `kids`, subdirectories of dir `d` of the tree appended to,
    /// which `names` lead to from `root`.
    fn adopt<'s>(
        &'s self,
        s: &rayon::Scope<'s>,
        root: &OwnedFd,
        names: &[CString],
        d: u32,
        kids: Vec<Child>,
    ) {
        // gone since it was listed: the change that removed it lists its
        // parent again
        let Ok(fd) = open_path(root, names) else {
            return;
        };
        let ids = self.tree.intern(kids.iter().map(|k| k.name.to_bytes()));
        self.spawn(s, Arc::new(fd), d, kids.into_iter().zip(ids).collect());
    }
}

impl Tree {
    /// Brings the tree up to date with `changes`: lists each dir the
    /// changes touched again, one bulk read each, then scans the
    /// subdirectories new in them in one walk on `pool`. Returns what
    /// changed. On an error the tree is left as it was.
    pub(crate) fn apply(
        &mut self,
        changes: &Changes,
        opts: &ScanOptions,
        pool: &Pool,
    ) -> Result<Applied, ApplyError> {
        if changes.is_empty() {
            return Ok(Applied {
                new: self.count() as u32,
                ..Applied::default()
            });
        }
        let (dirty, fresh) = self.touched(changes).ok_or(ApplyError::FullScan)?;
        let root_err = |e: Errno| ApplyError::Scan(ScanError::Root(e.into()));
        let root =
            sys::open_root(Path::new(OsStr::from_bytes(self.name_at(0)))).map_err(root_err)?;
        let dev = sys::dir_stat(root.as_fd()).map_err(root_err)?.dev;
        let lister = lister(&root, opts).map_err(root_err)?;
        sys::raise_fd_limit();
        sys::keep_placeholders_remote();
        let n = self.count();
        let mut log = Log::default();
        // listed afresh: everything below them goes, and comes back as new
        for &d in &fresh {
            self.take_out(&self.children_at(d), &mut log);
        }
        let dirty: Vec<u32> = dirty.into_iter().filter(|&d| !self.gone(d)).collect();
        // found again by listing them
        if log.linked
            || dirty
                .iter()
                .any(|&d| self.record(d).flags & Record::LINKED != 0)
        {
            self.links.retain(|_, d| dirty.binary_search(d).is_err());
        }
        if (self.largest.iter()).any(|f| dirty.binary_search(&f.dir).is_ok()) {
            Arc::make_mut(&mut self.largest).retain(|f| dirty.binary_search(&f.dir).is_err());
        }
        self.prune(log.linked);
        log.linked = false;
        let mut new = Vec::new();
        // parents first, so a dir gone with its parent is not listed
        for &d in &dirty {
            // only when this live view ends, and its tree with it
            if opts.stop.now() {
                break;
            }
            if !self.gone(d) {
                let kids = self.relist(&root, d, opts, &mut log);
                if !kids.is_empty() {
                    new.push((self.names_to(d), d, kids));
                }
            }
        }
        self.prune(log.linked);
        if !new.is_empty() {
            self.scan_new(&root, new, dev, lister, pool, opts);
        }
        for i in n as u32..self.count() as u32 {
            if (self.record(i).parent as usize) < n {
                log.add(self.path_at(i), self.size_at(i) as i64);
            }
        }
        let moved = self.compact();
        let new = match &moved {
            Some(id) => id[..n].iter().filter(|&&k| k != u32::MAX).count(),
            None => n,
        };
        Ok(Applied {
            deltas: log.deltas(),
            new: new as u32,
            moved,
        })
    }

    /// Removes `kids`, subfolders of one folder, and everything below them,
    /// and logs that.
    fn take_out(&mut self, kids: &[u32], log: &mut Log) {
        for &k in kids {
            log.add(self.path_at(k), -(self.size_at(k) as i64));
        }
        log.linked |= self.remove(kids);
    }

    /// Scans `new`, the subdirectories new in dirs listed again, in one
    /// walk appending to the tree.
    fn scan_new(
        &mut self,
        root: &OwnedFd,
        new: Vec<(Vec<CString>, u32, Vec<Child>)>,
        dev: u64,
        lister: sys::Lister,
        pool: &Pool,
        opts: &ScanOptions,
    ) {
        let links = std::mem::take(&mut self.links);
        let walk = Walk::new(
            Builder::append(self),
            links,
            dev,
            lister,
            opts.stop.clone(),
            pool.gate(),
        );
        // each parent is opened again from the root, rather than kept open
        // since its listing, so no more dirs are open at once than in a scan
        walk.run(&pool.threads, |s| {
            for (names, d, kids) in new {
                let walk = &walk;
                s.spawn(move |s| walk.adopt(s, root, &names, d, kids));
            }
        });
        walk.finish_into(self);
    }

    /// The dirs `changes` touched or named, and those of them to list
    /// afresh, with everything below them. `None` if that is the root: a
    /// full scan.
    fn touched(&self, changes: &Changes) -> Option<(BTreeSet<u32>, Vec<u32>)> {
        // a lookup by name of the children of each dir walked through
        let mut lookups: HashMap<u32, HashMap<&[u8], u32>> = HashMap::new();
        // the deepest dir of `path` in the tree, and whether that is all of
        // it
        let mut find = |path: &[u8]| {
            let mut d = 0;
            if path.is_empty() {
                return (d, true);
            }
            for name in path.split(|&b| b == b'/') {
                let kids = lookups.entry(d).or_insert_with(|| {
                    let kids = self.children_at(d).into_iter();
                    kids.map(|k| (self.name_at(k), k)).collect()
                });
                match kids.get(name) {
                    Some(&k) => d = k,
                    None => return (d, false),
                }
            }
            (d, true)
        };
        let mut dirty: BTreeSet<u32> = changes.dirs.iter().copied().collect();
        for path in &changes.changed {
            let (d, exact) = find(path);
            let r = self.record(d);
            // a dir is in its parent's listing too, by name
            if exact && d != 0 {
                dirty.insert(r.parent);
            }
            // nothing below a mount point is in the tree
            if r.flags & Record::OTHER_DEVICE == 0 {
                dirty.insert(d);
            }
        }
        let mut fresh = Vec::new();
        for path in &changes.rescan {
            let (d, exact) = find(path);
            if exact && d == 0 {
                return None;
            }
            if self.record(d).flags & Record::OTHER_DEVICE == 0 {
                dirty.insert(d);
                // else what is missing is new in `d`, and scanned whole
                if exact {
                    fresh.push(d);
                }
            }
        }
        Some((dirty, fresh))
    }

    /// Lists dir `d` again: its own blocks and files anew, and its
    /// subdirectories gone since removed. Returns the new ones, to scan.
    /// `root` is the root's fd.
    fn relist(&mut self, root: &OwnedFd, d: u32, opts: &ScanOptions, log: &mut Log) -> Vec<Child> {
        let kids = self.children_at(d);
        let opened = self
            .open(root, d)
            .and_then(|fd| Ok((sys::dir_stat(fd.as_fd())?, lister(&fd, opts)?, fd)));
        let (st, lister, fd) = match opened {
            Ok(opened) => opened,
            // listing the parent again finds that too
            Err(Errno::NOENT | Errno::NOTDIR) => {
                self.take_out(&[d], log);
                return Vec::new();
            }
            // like a scan: a dir that cannot be opened counts its own blocks
            Err(e) => {
                let own = self.own_blocks(root, d, opts.reclaimable);
                self.deny(d, &kids, own, e, &[], log);
                return Vec::new();
            }
        };
        let links = std::mem::take(&mut self.links);
        let gate = Gate::fixed(1);
        let walk = Walk::new(
            Builder::new(b"", false),
            links,
            st.dev,
            lister,
            Stop::default(),
            gate,
        );
        let listing = walk.read(&fd, Own::of(&st, opts.reclaimable));
        walk.own(d, &listing.claimed);
        self.links = walk.links.into_inner().unwrap();
        let files = listing.files.into_iter();
        self.offer(files.map(|(bytes, name)| LargeFile {
            bytes,
            dir: d,
            name,
        }));
        if let Some(e) = listing.denied {
            self.deny(d, &kids, listing.own, e, &listing.claimed, log);
            return Vec::new();
        }
        let own = listing.own;
        let by = self.set(d, linked(&listing.claimed), 0, own.bytes, own.private);
        if by != 0 {
            log.add(self.path_at(d), by);
        }

        // the subdirectories before, by name
        let names = Arc::clone(&self.names);
        let mut before: HashMap<&[u8], u32> = (kids.iter())
            .map(|&k| (&names[self.record(k).name as usize][..], k))
            .collect();
        let mut gone = Vec::new();
        let mut new = Vec::new();
        for kid in listing.kids {
            let other = kid.mount || kid.dev != st.dev;
            match before.remove(kid.name.to_bytes()) {
                // still there, the same dir, on the same side of a mount
                // point. Another dir that took its name is listed afresh
                Some(k)
                    if (self.record(k).flags & Record::OTHER_DEVICE != 0) == other
                        && self.record(k).ino == kid.ino as u32 => {}
                Some(k) => {
                    gone.push(k);
                    new.push(kid);
                }
                None => new.push(kid),
            }
        }
        gone.extend(before.into_values());
        self.take_out(&gone, log);
        new.retain(|kid| {
            if !kid.mount && kid.dev == st.dev {
                return true;
            }
            let name = self.push_name(kid.name.to_bytes());
            let record = Record {
                parent: d,
                name,
                flags: Record::OTHER_DEVICE,
                errno: 0,
                ino: kid.ino as u32,
                own: 0,
            };
            self.push(record, 0);
            false
        });
        new
    }

    /// Flags dir `d` [`Record::DENIED`] with `own` bytes, like a scan that
    /// could not list it, or only in part, and then counts `claimed`.
    /// Removes its subdirectories `kids`.
    fn deny(
        &mut self,
        d: u32,
        kids: &[u32],
        own: Own,
        e: Errno,
        claimed: &[(u64, u64)],
        log: &mut Log,
    ) {
        self.take_out(kids, log);
        let errno = e.raw_os_error() as u16;
        let by = self.set(
            d,
            Record::DENIED | linked(claimed),
            errno,
            own.bytes,
            own.private,
        );
        if by != 0 {
            log.add(self.path_at(d), by);
        }
    }

    /// The own blocks of dir `d`, from its parent, or 0 if that cannot be
    /// opened either.
    fn own_blocks(&self, root: &OwnedFd, d: u32, reclaimable: bool) -> Own {
        let r = self.record(d);
        let name = CString::new(self.raw_name(r.name)).expect("names hold no NUL");
        let st = (d != 0)
            .then(|| self.open(root, r.parent).ok())
            .flatten()
            .and_then(|parent| sys::child_stat(parent.as_fd(), &name).ok());
        st.map_or(
            Own {
                bytes: 0,
                private: 0,
            },
            |st| Own::of(&st, reclaimable),
        )
    }

    /// Opens dir `d` from the root's fd down: see [`open_path`].
    fn open(&self, root: &OwnedFd, d: u32) -> rustix::io::Result<OwnedFd> {
        open_path(root, &self.names_to(d))
    }

    /// The names from the root down to dir `d`.
    fn names_to(&self, d: u32) -> Vec<CString> {
        let mut names = Vec::new();
        let mut i = d;
        while i != 0 {
            let r = self.record(i);
            names.push(CString::new(self.raw_name(r.name)).expect("names hold no NUL"));
            i = r.parent;
        }
        names.reverse();
        names
    }
}

/// Opens the dir `names` lead to from `root`, one `openat` per name, so no
/// path is built and no symlink below the root is followed.
fn open_path(root: &OwnedFd, names: &[CString]) -> rustix::io::Result<OwnedFd> {
    // a fresh open of the root, which reads from the start
    let mut fd = sys::open_child(root.as_fd(), c".")?;
    for name in names {
        fd = sys::open_child(fd.as_fd(), name)?;
    }
    Ok(fd)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // the test makes and changes a tree of files
mod tests {
    use super::*;
    use crate::tree::{LARGEST, cache::Derived, derive};
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::mpsc;

    /// How many sets of changes are tried.
    const CASES: u32 = 256;

    /// Every folder by its path below the root, with its total and own
    /// bytes and why it could not be read, sorted: what a tree says,
    /// whatever its ids.
    fn folders(tree: &Tree) -> Vec<(Vec<u8>, u64, u64, Option<String>)> {
        let mut out = Vec::new();
        let mut stack = vec![0];
        while let Some(k) = stack.pop() {
            let (size, own) = (tree.size_at(k), tree.own_at(k));
            out.push((crate::tree::below(tree, k), size, own, tree.error_at(k)));
            stack.extend(tree.children_at(k));
        }
        out.sort();
        out
    }

    /// The first folder whose kept sums or subfolders are not those
    /// derived from the records.
    fn wrong_sums(tree: &Tree) -> Option<u32> {
        let (kept, right) = (tree.cache.get().unwrap(), derive(tree));
        let of = |d: &Derived, i: u32| {
            let at = i as usize;
            let mut kids = d.children(i);
            kids.sort_unstable();
            (d.size[at], d.private.get(at), d.denied[at], kids)
        };
        (0..tree.count() as u32).find(|&i| of(kept, i) != of(&right, i))
    }

    /// The dirs below `root`, each relative to it, sorted; the root is "".
    /// None below one that cannot be read.
    fn dirs(root: &Path) -> Vec<PathBuf> {
        let mut out = vec![PathBuf::new()];
        let mut i = 0;
        while i < out.len() {
            let mut kids: Vec<PathBuf> = (fs::read_dir(root.join(&out[i])).into_iter().flatten())
                .map(|e| e.unwrap())
                .filter(|e| e.file_type().unwrap().is_dir())
                .map(|e| out[i].join(e.file_name()))
                .collect();
            kids.sort();
            out.extend(kids);
            i += 1;
        }
        out
    }

    /// Makes `dir` and every dir below it readable again.
    fn allow(dir: &Path) {
        fs::set_permissions(dir, Permissions::from_mode(0o755)).unwrap();
        for e in fs::read_dir(dir).unwrap().map(|e| e.unwrap()) {
            if e.file_type().unwrap().is_dir() {
                allow(&e.path());
            }
        }
    }

    /// A change to make on disk, by numbers that pick among what is there.
    #[derive(Clone, Debug)]
    enum Op {
        /// Writes file `f{name}` of `blocks` 4 KiB blocks in a dir, over
        /// any there: a new file, or one that grew or shrank in place.
        Write { dir: u8, name: u8, blocks: u8 },
        /// Deletes a file of a dir, if it has any.
        Delete { dir: u8, file: u8 },
        /// Makes dir `d{name}` in a dir, with a file in it.
        Mkdir { dir: u8, name: u8 },
        /// Removes a dir with everything below it, but never the root.
        Rmdir { dir: u8 },
        /// Moves a dir into another, as `m{name}`.
        Move { dir: u8, to: u8, name: u8 },
        /// Makes a dir readable, or not, but never the root.
        Chmod { dir: u8, on: bool },
        /// Removes a dir like `Rmdir`, and makes another of its name, with
        /// a file in it.
        Replace { dir: u8 },
    }

    fn op() -> impl Strategy<Value = Op> {
        let n = any::<u8>;
        prop_oneof![
            (n(), 0..3u8, 0..4u8).prop_map(|(dir, name, blocks)| Op::Write { dir, name, blocks }),
            (n(), n()).prop_map(|(dir, file)| Op::Delete { dir, file }),
            (n(), 0..3u8).prop_map(|(dir, name)| Op::Mkdir { dir, name }),
            n().prop_map(|dir| Op::Rmdir { dir }),
            (n(), n(), 0..2u8).prop_map(|(dir, to, name)| Op::Move { dir, to, name }),
            (n(), any::<bool>()).prop_map(|(dir, on)| Op::Chmod { dir, on }),
            n().prop_map(|dir| Op::Replace { dir }),
        ]
    }

    /// Makes `op` below `root`, and returns the dirs whose listing it
    /// changed, as the OS reports them: relative to the root.
    fn make(root: &Path, op: &Op) -> Vec<PathBuf> {
        let mut dirs = dirs(root);
        // nothing is made in, or moved out of, a dir that cannot be read
        if !matches!(op, Op::Chmod { .. } | Op::Rmdir { .. } | Op::Replace { .. }) {
            dirs.retain(|d| fs::read_dir(root.join(d)).is_ok());
        }
        let pick = |i: u8| dirs[usize::from(i) % dirs.len()].clone();
        match *op {
            Op::Write { dir, name, blocks } => {
                let dir = pick(dir);
                let bytes = vec![7; usize::from(blocks) * 4096];
                fs::write(root.join(&dir).join(format!("f{name}")), bytes).unwrap();
                vec![dir]
            }
            Op::Delete { dir, file } => {
                let dir = pick(dir);
                let mut files: Vec<PathBuf> = (fs::read_dir(root.join(&dir)).unwrap())
                    .map(|e| e.unwrap())
                    .filter(|e| e.file_type().unwrap().is_file())
                    .map(|e| e.path())
                    .collect();
                files.sort();
                if files.is_empty() {
                    return Vec::new();
                }
                fs::remove_file(&files[usize::from(file) % files.len()]).unwrap();
                vec![dir]
            }
            Op::Mkdir { dir, name } => {
                let dir = pick(dir);
                let new = root.join(&dir).join(format!("d{name}"));
                if new.exists() {
                    return Vec::new();
                }
                fs::create_dir(&new).unwrap();
                fs::write(new.join("f0"), vec![7; 4096]).unwrap();
                vec![dir.join(format!("d{name}")), dir]
            }
            Op::Rmdir { dir } => {
                let dir = pick(dir);
                let Some(parent) = dir.parent() else {
                    return Vec::new();
                };
                allow(&root.join(&dir));
                // every dir emptied on the way, then the one it was in. An
                // empty dir has nothing to empty: only its parent changes
                let holds = |d: &PathBuf| fs::read_dir(root.join(d)).unwrap().next().is_some();
                let mut touched = self::dirs(root);
                touched.retain(|d| d.starts_with(&dir) && holds(d));
                fs::remove_dir_all(root.join(&dir)).unwrap();
                touched.push(parent.into());
                touched
            }
            Op::Move { dir, to, name } => {
                let (dir, to) = (pick(dir), pick(to));
                let new = to.join(format!("m{name}"));
                let Some(parent) = dir.parent() else {
                    return Vec::new();
                };
                // not into itself, nor over another
                if to.starts_with(&dir) || root.join(&new).exists() {
                    return Vec::new();
                }
                fs::rename(root.join(&dir), root.join(&new)).unwrap();
                vec![parent.into(), to]
            }
            Op::Chmod { dir, on } => {
                let dir = pick(dir);
                // root reads any dir
                if dir.parent().is_none() || rustix::process::geteuid().is_root() {
                    return Vec::new();
                }
                let mode = if on { 0o755 } else { 0o000 };
                fs::set_permissions(root.join(&dir), Permissions::from_mode(mode)).unwrap();
                vec![dir]
            }
            Op::Replace { dir } => {
                let mut touched = make(root, &Op::Rmdir { dir });
                if !touched.is_empty() {
                    let dir = pick(dir);
                    fs::create_dir(root.join(&dir)).unwrap();
                    fs::write(root.join(&dir).join("f0"), vec![7; 4096]).unwrap();
                    touched.push(dir);
                }
                touched
            }
        }
    }

    /// An empty dir removed and another moved to its name, between two
    /// looks at their parent: the OS reports the parent alone.
    #[test]
    fn a_dir_replaced_by_another_of_its_name_is_listed_again() {
        let opts = ScanOptions::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("empty")).unwrap();
        fs::create_dir(root.join("full")).unwrap();
        fs::write(root.join("full/f"), vec![7; 8192]).unwrap();
        let pool = Pool::new(&opts).unwrap();
        let mut tree = scan(root, &opts).unwrap();
        fs::remove_dir(root.join("empty")).unwrap();
        fs::rename(root.join("full"), root.join("empty")).unwrap();
        let changes = Changes {
            changed: vec![Box::default()],
            ..Changes::default()
        };
        tree.apply(&changes, &opts, &pool).unwrap();
        assert_eq!(folders(&tree), folders(&scan(root, &opts).unwrap()));
    }

    /// A folder listed again counts the multiply-linked file it counted
    /// before, each time.
    #[test]
    fn a_hard_link_counts_once_after_its_folder_is_listed_again() {
        let opts = ScanOptions::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for d in ["a", "b"] {
            fs::create_dir(root.join(d)).unwrap();
        }
        fs::write(root.join("a/f"), vec![7; 8192]).unwrap();
        fs::hard_link(root.join("a/f"), root.join("b/f")).unwrap();
        let pool = Pool::new(&opts).unwrap();
        let mut tree = scan(root, &opts).unwrap();
        let size = tree.size_at(0);
        let changes = Changes {
            changed: vec![b"a/f".as_slice().into(), b"b/f".as_slice().into()],
            ..Changes::default()
        };
        let sizes = [(); 2].map(|()| {
            tree.apply(&changes, &opts, &pool).unwrap();
            tree.size_at(0)
        });
        assert_eq!(sizes, [size; 2]);
    }

    /// The OS says to scan everything below a folder again: one in the tree,
    /// and one new right below the root, which takes no full scan.
    #[test]
    fn a_folder_to_scan_again_takes_no_full_scan() {
        let opts = ScanOptions::default();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("old/a/b")).unwrap();
        let pool = Pool::new(&opts).unwrap();
        let mut tree = scan(root, &opts).unwrap();
        fs::create_dir_all(root.join("new/c")).unwrap();
        for (path, name) in [("old/a/b/f", "old"), ("new/c/f", "new")] {
            fs::write(root.join(path), vec![7; 8192]).unwrap();
            let changes = Changes {
                rescan: vec![name.as_bytes().into()],
                ..Changes::default()
            };
            let applied = tree.apply(&changes, &opts, &pool);
            assert_eq!(applied.map(|_| ()).map_err(|e| format!("{e:?}")), Ok(()));
        }
        assert_eq!(folders(&tree), folders(&scan(root, &opts).unwrap()));
    }

    /// An update of 100 folders, told to stop once it listed 10, lists no
    /// more.
    #[test]
    fn a_large_update_stops_when_told_to() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let names: Vec<String> = (0..100).map(|k| k.to_string()).collect();
        for name in &names {
            fs::create_dir(root.join(name)).unwrap();
        }
        let asked = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&asked);
        let opts = ScanOptions {
            stop: Stop::new(move || n.fetch_add(1, Relaxed) >= 10),
            ..ScanOptions::default()
        };
        let mut tree = scan(root, &ScanOptions::default()).unwrap();
        for name in &names {
            fs::write(root.join(name).join("f"), vec![7; 4096]).unwrap();
        }
        let changes = Changes {
            changed: names.iter().map(|n| n.as_bytes().into()).collect(),
            ..Changes::default()
        };
        let applied = tree.apply(&changes, &opts, &Pool::new(&opts).unwrap());
        // the root, which holds them all, and 9 of them
        let changed = applied.unwrap().deltas.map(|d| d.len());
        assert_eq!((asked.load(Relaxed), changed), (11, Some(9)));
    }

    /// A panic in one scan thread ends the scan: no other waits for ever.
    #[test]
    fn a_panic_in_a_scan_thread_ends_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        for k in 0..8 {
            fs::create_dir(dir.path().join(k.to_string())).unwrap();
        }
        let root = dir.path().to_path_buf();
        let asked = AtomicUsize::new(0);
        let opts = ScanOptions {
            stop: Stop::new(move || match asked.fetch_add(1, Relaxed) {
                2 => panic!("in a scan thread"),
                _ => false,
            }),
            ..ScanOptions::default()
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let scanned = catch_unwind(AssertUnwindSafe(|| scan(&root, &opts).is_ok()));
            tx.send(scanned.map_err(|e| e.downcast_ref::<&str>().map(|s| s.to_string())))
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(Err(Some("in a scan thread".into())))
        );
    }

    /// After any changes on disk, a tree brought up to date with the dirs
    /// they touched says what a fresh scan says, also of the largest files,
    /// what it keeps is what its records add up to, and its deltas add up
    /// to the change of the total.
    #[test]
    fn apply_equals_a_fresh_scan() {
        let opts = ScanOptions {
            threads: NonZeroUsize::new(2),
            reclaimable: true,
            ..ScanOptions::default()
        };
        let pool = Pool::new(&opts).unwrap();
        let ops = proptest::collection::vec(proptest::collection::vec(op(), 1..6), 1..6);
        // the same cases every run
        let mut runner = TestRunner::new_with_rng(
            ProptestConfig::with_cases(CASES),
            proptest::test_runner::TestRng::deterministic_rng(
                proptest::test_runner::RngAlgorithm::ChaCha,
            ),
        );
        let result = runner.run(&ops, |batches| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            // `d1` can lose several subfolders at once
            for d in ["d0/d0", "d1", "d1/d0", "d1/d1", "d1/d2"] {
                fs::create_dir_all(root.join(d)).unwrap();
                fs::write(root.join(d).join("f0"), vec![7; 8192]).unwrap();
            }
            let mut tree = scan(root, &opts).unwrap();
            for batch in &batches {
                let before = tree.size_at(0) as i64;
                let touched = batch.iter().flat_map(|op| make(root, op));
                let changes = Changes {
                    changed: touched.map(|p| p.as_os_str().as_bytes().into()).collect(),
                    ..Changes::default()
                };
                let applied = tree.apply(&changes, &opts, &pool).unwrap();
                let fresh = scan(root, &opts).unwrap();
                prop_assert_eq!(folders(&tree), folders(&fresh));
                prop_assert_eq!(wrong_sums(&tree), None);
                let gone = (0..tree.count() as u32).filter(|&i| tree.gone(i));
                prop_assert_eq!(tree.removed, gone.count());
                let largest = |t: &Tree| t.largest_paths(LARGEST);
                prop_assert_eq!(largest(&tree), largest(&fresh));
                let deltas: i64 = applied.deltas.iter().flatten().map(|&(_, d)| d).sum();
                prop_assert_eq!(deltas, tree.size_at(0) as i64 - before);
            }
            // so the temp dir can be removed
            allow(root);
            Ok(())
        });
        result.unwrap();
    }
}
