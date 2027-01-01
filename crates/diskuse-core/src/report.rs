//! The `diskuse scan` text output.

use crate::read::{FolderId, ReadTree};
use crate::tree::Record;
use std::cmp::Ordering;
use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;

/// The root's total, then its direct children and its own files, largest
/// first, ties by name bytes. `reclaimable` adds a second size column, the
/// bytes not shared with a clone. `top` appends that many of the largest
/// files. The first line says so if the tree is partial or stopped. Sizes
/// print in `units`.
pub fn report(tree: &impl ReadTree, reclaimable: bool, top: Option<usize>, units: Units) -> String {
    let root = FolderId::ROOT;
    let format_size = |n| units.format(n);
    let denied = count_denied(tree);
    let sizes = |size: u64, private: u64| match reclaimable {
        true => format!("{:>10}  {:>10}", format_size(size), format_size(private)),
        false => format!("{:>10}", format_size(size)),
    };

    let mut out = format!(
        "{}  {}",
        sizes(tree.size(root), tree.reclaimable(root)),
        printable(tree.name(root))
    );
    if denied > 0 {
        write!(out, "  (partial: {denied} denied)").unwrap();
    }
    if tree.stopped() {
        out.push_str(INCOMPLETE);
    }
    out.push('\n');

    // (size, private, name bytes for the tie-break, label)
    let mut rows: Vec<(u64, u64, &[u8], String)> = (tree.children(root))
        .map(|i| {
            let name = tree.name(i);
            let label = format!("{}/{}", printable(name), suffix(tree, i));
            (tree.size(i), tree.reclaimable(i), name, label)
        })
        .collect();
    // the root's own files, and of them what deleting them frees
    if tree.own(root) > 0 {
        let private = tree.own_private(0);
        rows.push((tree.own(root), private, b"[files]", "[files]".into()));
    }
    rows.sort_by(|a, b| largest_first((a.0, a.2), (b.0, b.2)));
    for (size, private, _, label) in rows {
        writeln!(out, "{}  {label}", sizes(size, private)).unwrap();
    }
    if let Some(n) = top {
        out.push_str("\nlargest files:\n");
        for (path, size) in tree.largest_files(n) {
            let path = printable(path.as_os_str().as_bytes());
            writeln!(out, "{:>10}  {path}", format_size(size)).unwrap();
        }
    }
    out
}

/// `name` to show on one line: bytes that are not UTF-8 replaced, and
/// control characters and those that reorder text escaped, as `\x1b` or
/// `\u{202e}`, so no name can move the cursor or pass for another row.
pub fn printable(name: &[u8]) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(name).chars() {
        match c {
            _ if c.is_ascii_control() => write!(out, "\\x{:02x}", c as u32).unwrap(),
            _ if c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                write!(out, "\\u{{{:x}}}", c as u32).unwrap();
            }
            _ => out.push(c),
        }
    }
    out
}

/// After the root's line of a stopped scan.
const INCOMPLETE: &str = "  (incomplete: scan stopped)";

/// The output order of `(size, name)` pairs: largest first, ties by name
/// bytes, so output never depends on scan order.
pub fn largest_first(a: (u64, &[u8]), b: (u64, &[u8])) -> Ordering {
    b.0.cmp(&a.0).then(a.1.cmp(b.1))
}

/// How many directories could not be read.
fn count_denied(tree: &impl ReadTree) -> usize {
    (0..tree.count() as u32)
        .filter(|&i| tree.record(i).flags & Record::DENIED != 0)
        .count()
}

/// The marker after a directory's name: ` (denied: EACCES)`,
/// ` (other device)`, ` (partial)` or nothing.
pub(crate) fn suffix(tree: &impl ReadTree, id: FolderId) -> String {
    if let Some(error) = tree.error(id) {
        format!(" (denied: {error})")
    } else if tree.other_device(id) {
        " (other device)".into()
    } else if tree.partial(id) {
        " (partial)".into()
    } else {
        String::new()
    }
}

/// How sizes print: in powers of 1024 (KiB, MiB, GiB), as `du` and ncdu,
/// or of 1000 (kB, MB, GB), as Finder and disk makers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Units {
    #[default]
    Binary,
    Decimal,
}

impl Units {
    fn base(self) -> u64 {
        match self {
            Self::Binary => 1024,
            Self::Decimal => 1000,
        }
    }

    /// The other units.
    pub fn toggled(self) -> Self {
        match self {
            Self::Binary => Self::Decimal,
            Self::Decimal => Self::Binary,
        }
    }

    /// `n B` below 1 KiB (1 kB), else one decimal.
    pub fn format(self, n: u64) -> String {
        let units = match self {
            Self::Binary => ["KiB", "MiB", "GiB", "TiB", "PiB"],
            Self::Decimal => ["kB", "MB", "GB", "TB", "PB"],
        };
        let base = self.base();
        if n < base {
            return format!("{n} B");
        }
        let mut v = n as f64 / base as f64;
        let mut unit = 0;
        // what would round up to `base` is 1.0 of the next unit
        while v >= base as f64 - 0.05 && unit < units.len() - 1 {
            v /= base as f64;
            unit += 1;
        }
        format!("{v:.1} {}", units[unit])
    }

    /// Which unit `n` prints in: 0 from 1 GiB (GB) on, 1 from 1 MiB, 2
    /// from 1 KiB, 3 below.
    pub fn tier(self, n: u64) -> usize {
        let base = self.base();
        match n {
            _ if n >= base.pow(3) => 0,
            _ if n >= base.pow(2) => 1,
            _ if n >= base => 2,
            _ => 3,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_escapes_what_is_not_text() {
        let name = "plain \u{e9}\x1b]0;title\x07\nrow\x7f\u{9b}2J\u{202e}cod.exe".as_bytes();
        assert_eq!(
            printable(&[name, b"\xff."].concat()),
            "plain \u{e9}\\x1b]0;title\\x07\\x0arow\\x7f\\u{9b}2J\\u{202e}cod.exe\u{fffd}."
        );
    }

    /// A size that rounds up to 1024 (1000) of a unit prints in the next.
    #[test]
    fn sizes_never_print_1024_of_a_unit() {
        let binary = [(1 << 30) - 4096, 1000 << 20].map(|n| Units::Binary.format(n));
        assert_eq!(binary, ["1.0 GiB", "1000.0 MiB"]);
        assert_eq!(Units::Decimal.format(999_999_488), "1.0 GB");
    }
}
