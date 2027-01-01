//! Following changes on disk while the browser is open. On macOS an
//! FSEvents stream from the event id taken when the scan started reports
//! every change below the root, the ones made while the scan ran first,
//! and [`Tree::apply`] lists the dirs they touched again.
//!
//! A saved scan is never brought up to date this way: Apple calls the
//! recorded history "advisory rather than a definitive list of all changes
//! to the volume", as another OS or another Mac can change a disk without
//! it. So every launch scans afresh, and only changes seen live, which the
//! kernel reports and flags when it drops any, are applied.
//!
//! Elsewhere [`Watch::start`] is always `None`, and an open browser follows
//! only the dirs it shows ([`DirWatch`]).

use crate::live::Reason;
use crate::scan::Applied;
use crate::sys::{self, Event};
use crate::tree::{Raw, Record, Tree, dir_path};
use rustix::fd::AsFd;
use rustix::io::Errno;
use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// How long the stream must stay quiet after the replay of the changes
/// made during the scan ends before they are applied. FSEvents sends the
/// changes of the moments before the stream started again, just after the
/// replay ends.
const QUIET: Duration = Duration::from_millis(200);
/// The longest wait for that quiet after the replay ends, as a busy disk is
/// never quiet. Later changes are applied with the live ones.
const QUIET_MAX: Duration = Duration::from_secs(2);
/// The longest wait for the replay to end before a full scan instead.
const REPLAY_MAX: Duration = Duration::from_secs(30);
/// How often a dir shown without an inotify watch is listed again, at
/// most.
const POLL: Duration = Duration::from_secs(2);
/// Listing the dirs shown again waits this many times as long as the last
/// listing took, so it takes at most a tenth of a core.
const BACKOFF: u32 = 10;

/// Changes below a root, as paths relative to it: names joined by `/`,
/// `""` for the root itself. Or as dirs of a tree of it.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    /// Where something changed.
    pub changed: Vec<Box<[u8]>>,
    /// Where everything below is to be listed again.
    pub rescan: Vec<Box<[u8]>>,
    /// Dirs to list again, by record id in the tree they are for.
    pub dirs: Vec<u32>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.rescan.is_empty() && self.dirs.is_empty()
    }

    /// Adds `other`, changes of the same tree.
    pub fn merge(&mut self, other: Changes) {
        self.changed.extend(other.changed);
        self.rescan.extend(other.rescan);
        self.dirs.extend(other.dirs);
    }
}

pub(crate) enum Poll {
    /// The replay has not ended, or the stream has not gone quiet after it.
    /// Or no dir shown is due to be listed again.
    Wait,
    /// Changes were missed, this once: only a full scan finds them.
    Lost(Reason),
    Changes(Changes),
}

/// A stream of the changes below a root, from when a scan of it started.
pub(crate) struct Watch {
    stream: sys::Stream,
    rx: Receiver<Vec<Event>>,
    /// The real root and ignored dir, without a trailing `/`, so `/` is
    /// `""`.
    root: Vec<u8>,
    ignore: Option<Vec<u8>>,
    firmlinks: Firmlinks,
    pending: Changes,
    /// Why changes were lost, if they were.
    lost: Option<Reason>,
    started: Instant,
    /// When the replay ended, if it has.
    replayed: Option<Instant>,
    /// When the last batch came.
    last: Instant,
    /// The replay ended and the stream went quiet once.
    settled: bool,
    /// [`sys::Stream::flush`] ran after the replay ended.
    flushed: bool,
}

impl Watch {
    /// Watches `root` from when `tree`, a scan of it, started, ignoring
    /// changes below `ignore`. `None` where the OS keeps no record of changes
    /// ([`sys::records_changes`]).
    pub fn start(root: &Path, tree: &Tree, ignore: Option<&Path>) -> Option<Self> {
        if tree.since == 0 {
            return None;
        }
        // event paths are real paths
        let real = std::fs::canonicalize(root).ok()?;
        let dev = sys::dir_stat(sys::open_root(&real).ok()?.as_fd()).ok()?.dev;
        if !sys::records_changes(dev) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        let path = CString::new(real.as_os_str().as_bytes()).ok()?;
        let stream = sys::watch(&path, tree.since, tx)?;
        let trim = |path: &Path| {
            let path = path.as_os_str().as_bytes();
            path.strip_suffix(b"/").unwrap_or(path).to_vec()
        };
        let ignore = ignore.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.into()));
        let now = Instant::now();
        Some(Self {
            stream,
            rx,
            root: trim(&real),
            ignore: ignore.as_deref().map(trim),
            firmlinks: Firmlinks(sys::firmlinks()),
            pending: Changes::default(),
            lost: None,
            started: now,
            replayed: None,
            last: now,
            settled: false,
            flushed: false,
        })
    }

    /// The changes since the last poll, once the replay has ended and the
    /// stream has gone quiet after it; from then on, whatever came.
    pub fn poll(&mut self) -> Poll {
        while let Ok(batch) = self.rx.try_recv() {
            self.add(batch);
        }
        let now = Instant::now();
        // said once: the stream goes on with the changes after
        if let Some(why) = self.lost.take() {
            return Poll::Lost(why);
        }
        if !self.settled && self.replayed.is_some() && !self.flushed {
            // the replay ends with what the service has seen, so changes made
            // just before may still be on their way: ask for them, then wait
            // for quiet as usual
            self.flushed = true;
            self.stream.flush();
            while let Ok(batch) = self.rx.try_recv() {
                self.add(batch);
            }
        }
        if !self.settled {
            let Some(replayed) = self.replayed else {
                if now - self.started <= REPLAY_MAX {
                    return Poll::Wait;
                }
                // those made while scanning are missed; the ones since
                // are still to come
                self.settled = true;
                return Poll::Lost(Reason::NoReplay);
            };
            if now - self.last < QUIET && now - replayed < QUIET_MAX {
                return Poll::Wait;
            }
            self.settled = true;
        }
        Poll::Changes(std::mem::take(&mut self.pending))
    }

    fn add(&mut self, batch: Vec<Event>) {
        self.last = Instant::now();
        for e in batch {
            match e {
                Event::Lost(why) => self.lost = self.lost.or(Some(why)),
                Event::HistoryDone => self.replayed = self.replayed.or(Some(self.last)),
                Event::Changed(path) => {
                    if let Some(path) = self.below(&path) {
                        self.pending.changed.push(path);
                    }
                }
                Event::Rescan(path) => {
                    if let Some(path) = self.below(&path) {
                        self.pending.rescan.push(path);
                    } else if self.above(&path) {
                        self.pending.rescan.push(Box::default());
                    }
                }
            }
        }
    }

    /// Whether the root is inside `path`, in either form.
    fn above(&self, path: &[u8]) -> bool {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        let forms = self.firmlinks.forms(path);
        forms.iter().any(|p| inside(&self.root, p))
    }

    /// `path` relative to the root, unless it is outside it or ignored.
    /// Tried in both forms [`Firmlinks::forms`] gives, firmlink first.
    fn below(&self, path: &[u8]) -> Option<Box<[u8]>> {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        let forms = self.firmlinks.forms(path);
        if let Some(ignore) = &self.ignore
            && forms.iter().any(|p| inside(p, ignore))
        {
            return None;
        }
        forms.iter().find_map(|p| match p[..] == self.root {
            true => Some(Box::default()),
            false => Some(p.strip_prefix(&self.root[..])?.strip_prefix(b"/")?.into()),
        })
    }
}

/// Whether `path` is `dir` or below it. `""` is `/`.
fn inside(path: &[u8], dir: &[u8]) -> bool {
    path == dir || (path.strip_prefix(dir)).is_some_and(|rest| rest.starts_with(b"/"))
}

/// The macOS firmlinks, `(firmlink, its target)`, such as `/Users` and
/// `/System/Volumes/Data/Users`: one dir seen at two paths. FSEvents reports
/// a change below one at the firmlink's path, even to a watch of the
/// target's, so a root below `/System/Volumes/Data` needs the target's form
/// and `/` the firmlink's.
struct Firmlinks(Vec<sys::Firmlink>);

impl Firmlinks {
    /// `path` in firmlink form, then in target form. Both are `path` if no
    /// firmlink leads to it.
    fn forms(&self, path: &[u8]) -> [Vec<u8>; 2] {
        let swap = |from: &[u8], to: &[u8]| {
            (inside(path, from)).then(|| [to, &path[from.len()..]].concat())
        };
        let link = self.0.iter().find_map(|(l, t)| swap(t, l));
        let target = self.0.iter().find_map(|(l, t)| swap(l, t));
        [
            link.unwrap_or_else(|| path.to_vec()),
            target.unwrap_or_else(|| path.to_vec()),
        ]
    }
}

/// The dirs a browser shows, followed where the OS keeps no record of
/// changes: each is watched with inotify, or listed again on a timer where
/// that cannot work, on a network or FUSE filesystem, or once the watch
/// limit is reached. Changes in other dirs are not seen until the next
/// scan. The pattern of GIO, KDirWatch and the `notify` crate.
pub(crate) struct DirWatch {
    inotify: Option<sys::Inotify>,
    /// The record id of each dir shown, and its watch if it has one. At
    /// most three, so searched in order.
    dirs: Vec<(u32, Option<i32>)>,
    /// Dirs found changed, to list again.
    dirty: BTreeSet<u32>,
    /// When the dirs were last listed again, and how long that took.
    listed: Instant,
    took: Duration,
}

impl DirWatch {
    /// Follows no dirs yet, with inotify if `inotify`.
    pub fn new(inotify: bool) -> Self {
        Self {
            inotify: inotify.then(sys::Inotify::new).flatten(),
            dirs: Vec::new(),
            dirty: BTreeSet::new(),
            listed: Instant::now(),
            took: Duration::ZERO,
        }
    }

    /// Follows dirs `shown` of `tree` from now on, and no others. Mount
    /// points and dirs that could not be read are left out, as the tree
    /// has nothing below them.
    pub fn show(&mut self, tree: &Tree, shown: &[u32]) {
        let skip = Record::OTHER_DEVICE | Record::DENIED;
        let shown: Vec<u32> = (shown.iter().copied())
            .filter(|&d| tree.record(d).flags & skip == 0)
            .collect();
        let (kept, hidden): (Vec<_>, Vec<_>) =
            self.dirs.drain(..).partition(|(d, _)| shown.contains(d));
        self.dirs = kept;
        for (_, wd) in hidden {
            // one dir seen at two paths, through a bind mount, has one watch
            if let (Some(inotify), Some(wd)) = (&self.inotify, wd)
                && !self.dirs.iter().any(|&(_, w)| w == Some(wd))
            {
                inotify.remove(wd);
            }
        }
        for d in shown {
            if self.dirs.iter().any(|&(k, _)| k == d) {
                continue;
            }
            let path = CString::new(dir_path(tree, d)).expect("names hold no NUL");
            // a symlinked root is followed, as the scan does
            let watch = |i: &sys::Inotify| i.add(&path, d == 0).ok();
            let wd = match sys::Inotify::remote(&path) {
                true => None,
                false => self.inotify.as_ref().and_then(watch),
            };
            self.dirs.push((d, wd));
        }
    }

    /// The dirs of `tree` to list again now: those inotify saw change,
    /// and every [`POLL`] those without a watch, but never sooner than
    /// [`BACKOFF`] times the last listing took. Call [`DirWatch::listed`]
    /// once listed.
    pub fn poll(&mut self, tree: &Tree) -> Poll {
        if let Some(inotify) = &self.inotify {
            let (dirs, dirty) = (&self.dirs, &mut self.dirty);
            let of = |wd: i32| dirs.iter().filter(move |&&(_, w)| w == Some(wd));
            inotify.read(|note| match note {
                sys::Note::Changed(wd) => dirty.extend(of(wd).map(|&(d, _)| d)),
                // the dir is in its parent's listing, unless it is the root
                sys::Note::Gone(wd) => {
                    let parent = |d| match d {
                        0 => 0,
                        _ => tree.record(d).parent,
                    };
                    dirty.extend(of(wd).map(|&(d, _)| parent(d)));
                }
                sys::Note::Lost => dirty.extend(dirs.iter().map(|&(d, _)| d)),
            });
        }
        let since = self.listed.elapsed();
        let rest = self.took * BACKOFF;
        if since >= rest.max(POLL) {
            let polled = self.dirs.iter().filter(|(_, wd)| wd.is_none());
            self.dirty.extend(polled.map(|&(d, _)| d));
        }
        if self.dirty.is_empty() || since < rest {
            return Poll::Wait;
        }
        Poll::Changes(Changes {
            dirs: std::mem::take(&mut self.dirty).into_iter().collect(),
            ..Changes::default()
        })
    }

    /// The dirs [`DirWatch::poll`] gave were listed again, which took
    /// `took`.
    pub fn listed(&mut self, took: Duration) {
        self.listed = Instant::now();
        self.took = took;
    }
}

/// Every folder of a tree, each watched with inotify, where the OS keeps
/// no record of changes below a path (Linux). The pattern of the `notify`
/// crate's recursive mode.
pub(crate) struct TreeWatch {
    inotify: sys::Inotify,
    /// The watch of each folder, by id, if it has one.
    wd: Vec<Option<i32>>,
    /// The folder of each watch.
    dir: HashMap<i32, u32>,
    /// Folders found changed, to list again.
    dirty: BTreeSet<u32>,
}

impl TreeWatch {
    /// Watches every folder of `tree`. `None` without inotify, on a
    /// filesystem it would miss changes on, or with more folders than
    /// watches left.
    pub fn start(tree: &Tree) -> Option<Self> {
        let root = CString::new(dir_path(tree, 0)).expect("names hold no NUL");
        if sys::Inotify::remote(&root) {
            return None;
        }
        let mut watch = Self {
            inotify: sys::Inotify::new()?,
            wd: Vec::new(),
            dir: HashMap::new(),
            dirty: BTreeSet::new(),
        };
        watch.add(tree, 0).then_some(watch)
    }

    /// Watches the folders of `tree` from id `from` on. False once the
    /// watches run out.
    fn add(&mut self, tree: &Tree, from: u32) -> bool {
        self.wd.resize(tree.count(), None);
        let skip = Record::OTHER_DEVICE | Record::DENIED | Record::REMOVED;
        for d in from..tree.count() as u32 {
            if tree.record(d).flags & skip != 0 {
                continue;
            }
            let path = CString::new(dir_path(tree, d)).expect("names hold no NUL");
            // a symlinked root is followed, as the scan does
            match self.inotify.add(&path, d == 0) {
                Ok(wd) => {
                    self.wd[d as usize] = Some(wd);
                    // one dir seen at two paths, as through a bind mount,
                    // has one watch: the later path wins
                    self.dir.insert(wd, d);
                }
                Err(Errno::NOSPC) => return false,
                // gone since, which its parent's listing shows
                Err(_) => {}
            }
        }
        true
    }

    /// The folders of `tree` to list again: those inotify saw change.
    pub fn poll(&mut self, tree: &Tree) -> Poll {
        let (mut lost, mut gone) = (false, Vec::new());
        let (dir, dirty) = (&mut self.dir, &mut self.dirty);
        self.inotify.read(|note| match note {
            sys::Note::Changed(wd) => dirty.extend(dir.get(&wd)),
            // the folder is in its parent's listing, unless it is the root
            sys::Note::Gone(wd) => {
                if let Some(d) = dir.remove(&wd) {
                    dirty.insert(if d == 0 { 0 } else { tree.record(d).parent });
                }
                gone.push(wd);
            }
            sys::Note::Lost => lost = true,
        });
        // a folder moved keeps its watch: listing its new parent watches it
        // at its new path
        for wd in gone {
            self.inotify.remove(wd);
        }
        if lost {
            return Poll::Lost(Reason::Dropped);
        }
        match self.dirty.is_empty() {
            true => Poll::Wait,
            false => Poll::Changes(Changes {
                dirs: std::mem::take(&mut self.dirty).into_iter().collect(),
                ..Changes::default()
            }),
        }
    }

    /// Follows `tree` after [`Tree::apply`] did `applied` to it: its ids
    /// numbered again, and its new folders watched. False once the
    /// watches run out.
    pub fn applied(&mut self, tree: &Tree, applied: &Applied) -> bool {
        if let Some(moved) = &applied.moved {
            let mut wd = vec![None; tree.count()];
            // the folders new to the tree have no watch yet
            for (old, &new) in moved.iter().enumerate().take(self.wd.len()) {
                if new != u32::MAX {
                    wd[new as usize] = self.wd[old];
                }
            }
            self.dir.retain(|_, d| moved[*d as usize] != u32::MAX);
            self.dir.values_mut().for_each(|d| *d = moved[*d as usize]);
            self.wd = wd;
        }
        self.add(tree, applied.new)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::disallowed_methods)] // the test makes folders
mod tests {
    use super::*;
    use crate::scan::{ScanOptions, scan_live};

    /// "Scan everything below P again", with P above the root, is the whole
    /// root; beside it, or in the ignored folder, it is nothing.
    #[test]
    fn a_folder_above_the_root_to_scan_again_is_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let parent = std::fs::canonicalize(dir.path()).unwrap();
        let (root, ignored) = (parent.join("root"), parent.join("root/ignored"));
        std::fs::create_dir_all(&ignored).unwrap();
        let tree = scan_live(&root, &ScanOptions::default(), |_| {}).unwrap();
        let mut watch = Watch::start(&root, &tree, Some(&ignored)).unwrap();
        let mut rescan = |path: &Path| {
            watch.add(vec![Event::Rescan(path.as_os_str().as_bytes().into())]);
            std::mem::take(&mut watch.pending.rescan)
        };
        let whole: Vec<Box<[u8]>> = vec![Box::default()];
        assert_eq!(
            [
                rescan(Path::new("/")),
                rescan(&parent),
                rescan(&parent.join("")),
                rescan(&root),
                rescan(&root.join("a")),
                rescan(&parent.join("sibling")),
                rescan(&parent.join("roo")),
                rescan(&ignored),
            ],
            [
                whole.clone(),
                whole.clone(),
                whole.clone(),
                whole,
                vec![b"a"[..].into()],
                vec![],
                vec![],
                vec![],
            ]
        );
    }
}
