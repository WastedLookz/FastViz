//! File operations on a worker thread: copy, move, trash, delete, rename,
//! new folders and restoring from the trash. Results stream back as `Report`s.
//!
//! Nothing is ever overwritten: a name that is taken in the destination gets
//! " (2)", " (3)", ... before its extension. Drives are never moved, trashed
//! or deleted, nor folders with a drive mounted inside.
//!
//! A copy (or a move to another drive) first counts the files and bytes it
//! will copy, then reports the bytes copied as it goes, so the window can
//! show how far along it is and how long is left. Copies, moves, trashing and
//! deleting can be cancelled: they stop at once (or after the item in hand,
//! for trashing and deleting), and an item that was being copied when
//! cancelled is removed from the destination, so nothing is left half-done.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::prelude::*;

use crate::scan::{self, Entry};

pub enum Op {
    Copy(Vec<PathBuf>, PathBuf),
    Move(Vec<PathBuf>, PathBuf),
    Trash(Vec<PathBuf>),
    Delete(Vec<PathBuf>),
    Rename(PathBuf, String),
    /// A folder called `name` in `dir` (" (2)" and so on if it is taken).
    NewFolder(PathBuf, String),
    /// Put items trashed from these paths back.
    Restore(Vec<PathBuf>),
}

impl Op {
    /// "Copying 3 of 12…" in the status bar.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Copy(..) => "Copying",
            Self::Move(..) => "Moving",
            Self::Trash(_) => "Moving to Trash",
            Self::Delete(_) => "Deleting",
            Self::Rename(..) => "Renaming",
            Self::NewFolder(..) => "Creating",
            Self::Restore(_) => "Restoring",
        }
    }
}

/// How often counting and copying report progress.
const REPORT_EVERY: Duration = Duration::from_millis(100);

pub enum Report {
    /// About to handle item `done` (of `total`), called `name`.
    Progress {
        done: usize,
        total: usize,
        name: String,
    },
    /// Counting what is to be copied: files and bytes found so far.
    Preparing {
        files: u64,
        bytes: u64,
    },
    /// What the job will copy in all (more can be added later, when a move
    /// turns out to cross drives after all).
    Totals {
        files: u64,
        bytes: u64,
    },
    /// Files and bytes copied so far, over the whole job.
    Copied {
        files: u64,
        bytes: u64,
    },
    /// A file or folder now exists (pasted, renamed, created, restored).
    Added(Entry),
    /// No longer in its folder (moved away, trashed, deleted, renamed).
    Removed(PathBuf),
    /// Moved or renamed: cached thumbnails can follow it.
    Moved {
        from: PathBuf,
        to: PathBuf,
    },
    Failed {
        path: PathBuf,
        error: String,
    },
    /// These are on a volume without a trash; deleting them needs a confirmation.
    NoTrash(Vec<PathBuf>),
    Done {
        succeeded: usize,
        /// Stopped early by the cancellable.
        cancelled: bool,
    },
}

/// Runs `op` on a worker thread. Cancelling the returned cancellable stops it.
pub fn start(op: Op) -> (async_channel::Receiver<Report>, gio::Cancellable) {
    let (tx, rx) = async_channel::unbounded();
    let cancel = gio::Cancellable::new();
    let worker_cancel = cancel.clone();
    std::thread::Builder::new()
        .name("fileops".into())
        .spawn(move || {
            let (succeeded, cancelled) = run(op, &tx, &worker_cancel);
            let _ = tx.send_blocking(Report::Done {
                succeeded,
                cancelled,
            });
        })
        .expect("failed to spawn file operation thread");
    (rx, cancel)
}

/// Does `op`; returns how many items succeeded and whether it was cancelled
/// before it was done.
fn run(op: Op, tx: &async_channel::Sender<Report>, cancel: &gio::Cancellable) -> (usize, bool) {
    let send = |report| {
        let _ = tx.send_blocking(report);
    };
    let added = |path: &Path| {
        if let Some(entry) = scan::entry_for(path) {
            send(Report::Added(entry));
        }
    };
    let progress = |done: usize, paths: &[PathBuf]| {
        send(Report::Progress {
            done,
            total: paths.len(),
            name: paths[done]
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        });
    };
    let drives = mount_points();
    let mut succeeded = 0;
    let mut stopped = false;
    match op {
        Op::Copy(sources, dir) => {
            let all: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
            let (files, bytes) = tally(&all, cancel, &send);
            let mut copied = Copied::new(cancel, &send, files, bytes);
            for (done, source) in sources.iter().enumerate() {
                if cancel.is_cancelled() {
                    stopped = true;
                    break;
                }
                progress(done, &sources);
                match copy_into(source, &dir, &mut copied) {
                    Ok(target) => {
                        succeeded += 1;
                        added(&target);
                    }
                    Err(e) if is_cancel(&e) => {
                        stopped = true;
                        break;
                    }
                    Err(e) => send(failed(source, e)),
                }
            }
            copied.report(0, true);
        }
        Op::Move(sources, dir) => {
            // Drives stay put; refused before counting, which would walk them.
            let mut movable = Vec::with_capacity(sources.len());
            for source in sources {
                match check_no_drive(&source, &drives) {
                    Ok(()) => movable.push(source),
                    Err(e) => send(failed(&source, e)),
                }
            }
            let sources = movable;
            // What lives on another drive is copied, so it is counted first.
            let dir_device = fs::metadata(&dir).map(|m| m.dev()).ok();
            let crossing: Vec<&Path> = sources
                .iter()
                .filter(|source| source.parent() != Some(dir.as_path()))
                .filter(|source| {
                    fs::symlink_metadata(source).is_ok_and(|m| Some(m.dev()) != dir_device)
                })
                .map(PathBuf::as_path)
                .collect();
            let mut copied = if crossing.is_empty() {
                Copied::new(cancel, &send, 0, 0)
            } else {
                let (files, bytes) = tally(&crossing, cancel, &send);
                Copied::new(cancel, &send, files, bytes)
            };
            for (done, source) in sources.iter().enumerate() {
                if cancel.is_cancelled() {
                    stopped = true;
                    break;
                }
                progress(done, &sources);
                if source.parent() == Some(dir.as_path()) {
                    succeeded += 1;
                    continue;
                }
                let counted = crossing.contains(&source.as_path());
                match move_into(source, &dir, &mut copied, counted) {
                    Ok(target) => {
                        succeeded += 1;
                        send(Report::Moved {
                            from: source.clone(),
                            to: target.clone(),
                        });
                        send(Report::Removed(source.clone()));
                        added(&target);
                    }
                    Err(e) if is_cancel(&e) => {
                        stopped = true;
                        break;
                    }
                    Err(e) => send(failed(source, e)),
                }
            }
            copied.report(0, true);
        }
        Op::Trash(paths) => {
            let mut no_trash = Vec::new();
            for (done, path) in paths.iter().enumerate() {
                if cancel.is_cancelled() {
                    stopped = true;
                    break;
                }
                progress(done, &paths);
                if let Err(e) = check_no_drive(path, &drives) {
                    send(failed(path, e));
                    continue;
                }
                match gio::File::for_path(path).trash(None::<&gio::Cancellable>) {
                    Ok(()) => {
                        succeeded += 1;
                        send(Report::Removed(path.clone()));
                    }
                    Err(e) if e.matches(gio::IOErrorEnum::NotSupported) => {
                        no_trash.push(path.clone())
                    }
                    Err(e) => send(Report::Failed {
                        path: path.clone(),
                        error: e.message().to_owned(),
                    }),
                }
            }
            if !no_trash.is_empty() {
                send(Report::NoTrash(no_trash));
            }
        }
        Op::Delete(paths) => {
            for (done, path) in paths.iter().enumerate() {
                if cancel.is_cancelled() {
                    stopped = true;
                    break;
                }
                progress(done, &paths);
                match check_no_drive(path, &drives).and_then(|()| remove(path)) {
                    Ok(()) => {
                        succeeded += 1;
                        send(Report::Removed(path.clone()));
                    }
                    Err(e) => send(failed(path, e)),
                }
            }
        }
        Op::Rename(from, name) => {
            let to = from.with_file_name(&name);
            let result = if !valid_name(&name) {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid name “{name}”"),
                ))
            } else if same_inode(&from, &to) {
                // Case-only rename on a case-insensitive filesystem (FAT/exFAT/NTFS).
                fs::rename(&from, &to)
            } else if fs::symlink_metadata(&to).is_ok() {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("“{name}” already exists"),
                ))
            } else {
                fs::rename(&from, &to)
            };
            match result {
                Ok(()) => {
                    succeeded += 1;
                    send(Report::Moved {
                        from: from.clone(),
                        to: to.clone(),
                    });
                    send(Report::Removed(from));
                    added(&to);
                }
                Err(e) => send(failed(&from, e)),
            }
        }
        Op::NewFolder(dir, name) => {
            if !valid_name(&name) {
                send(failed(
                    &dir.join(&name),
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid name “{name}”"),
                    ),
                ));
            } else {
                // create_dir never replaces anything: if the name was taken
                // since the check, it fails.
                let path = unique_path(&dir, OsStr::new(&name), true);
                match fs::create_dir(&path) {
                    Ok(()) => {
                        succeeded += 1;
                        added(&path);
                    }
                    Err(e) => send(failed(&path, e)),
                }
            }
        }
        Op::Restore(paths) => {
            for path in restore(&paths) {
                succeeded += 1;
                added(&path);
            }
        }
    }
    (succeeded, stopped)
}

/// Files and bytes copied so far, reported to the window now and then.
struct Copied<'a> {
    cancel: &'a gio::Cancellable,
    send: &'a dyn Fn(Report),
    files: u64,
    bytes: u64,
    total_files: u64,
    total_bytes: u64,
    last: Option<Instant>,
    /// Least time between reports.
    every: Duration,
}

impl<'a> Copied<'a> {
    /// Starts counting a copy of `files` files and `bytes` bytes, and says so.
    fn new(cancel: &'a gio::Cancellable, send: &'a dyn Fn(Report), files: u64, bytes: u64) -> Self {
        if files > 0 {
            send(Report::Totals { files, bytes });
        }
        Self {
            cancel,
            send,
            files: 0,
            bytes: 0,
            total_files: files,
            total_bytes: bytes,
            last: None,
            every: REPORT_EVERY,
        }
    }

    /// Reports progress, with `partial` bytes of the file in hand; at most
    /// every `REPORT_EVERY` unless `now`.
    fn report(&mut self, partial: u64, now: bool) {
        if self.total_files == 0 {
            return;
        }
        if now || self.last.is_none_or(|last| last.elapsed() >= self.every) {
            (self.send)(Report::Copied {
                files: self.files,
                bytes: self.bytes + partial,
            });
            self.last = Some(Instant::now());
        }
    }

    fn file_done(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
        self.report(0, false);
    }

    /// More to copy than counted at the start.
    fn add_totals(&mut self, files: u64, bytes: u64) {
        self.total_files += files;
        self.total_bytes += bytes;
        (self.send)(Report::Totals {
            files: self.total_files,
            bytes: self.total_bytes,
        });
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }
}

/// The error a cancelled copy returns.
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

fn is_cancel(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted
}

/// Files and bytes in `paths`, as a copy sees them (symlinks are copied as
/// links, not followed), reporting the count now and then. Stops early when
/// cancelled.
fn tally(paths: &[&Path], cancel: &gio::Cancellable, send: &dyn Fn(Report)) -> (u64, u64) {
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut last = Instant::now();
    for path in paths {
        let mut stack = Vec::new();
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => stack.push(path.to_path_buf()),
            Ok(metadata) => {
                files += 1;
                if metadata.is_file() {
                    bytes += metadata.len();
                }
            }
            Err(_) => {}
        }
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if cancel.is_cancelled() {
                    return (files, bytes);
                }
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                    Ok(kind) => {
                        files += 1;
                        if kind.is_file()
                            && let Ok(metadata) = entry.metadata()
                        {
                            bytes += metadata.len();
                        }
                    }
                    Err(_) => {}
                }
                if last.elapsed() >= REPORT_EVERY {
                    send(Report::Preparing { files, bytes });
                    last = Instant::now();
                }
            }
        }
    }
    (files, bytes)
}

fn failed(path: &Path, error: io::Error) -> Report {
    Report::Failed {
        path: path.to_owned(),
        error: error.to_string(),
    }
}

/// Mount points from the kernel's table.
fn mount_points() -> Vec<PathBuf> {
    let Ok(table) = fs::read("/proc/self/mounts") else {
        return Vec::new();
    };
    table
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(1))
        .map(unescape)
        .collect()
}

/// The mount table writes spaces, tabs, newlines and backslashes as `\ooo`.
fn unescape(field: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let octal = field
            .get(i + 1..i + 4)
            .filter(|_| field[i] == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(field[i]);
                i += 1;
            }
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

/// Refuses a drive's mount point or a folder with one inside: moving it to
/// another drive would copy the drive and then delete it, and the Trash or
/// Delete would empty it.
fn check_no_drive(path: &Path, drives: &[PathBuf]) -> io::Result<()> {
    // Resolve ancestor symlinks for real directories (a symlink itself can be
    // moved or unlinked safely without touching its target).
    let check = if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        fs::canonicalize(path)?
    } else {
        path.to_path_buf()
    };
    match drives.iter().find(|mount| mount.starts_with(&check)) {
        Some(mount) if mount == &check => Err(io::Error::other("it's a mounted drive")),
        Some(_) => Err(io::Error::other("a drive is mounted inside it")),
        None => Ok(()),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

fn same_inode(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
}

/// Whether `dir` is `source` or sits inside it, resolving symlinks for real directories.
fn is_inside(dir: &Path, source: &Path) -> bool {
    if dir.starts_with(source) {
        return true;
    }
    if fs::symlink_metadata(source).is_ok_and(|m| m.is_dir())
        && let (Ok(canon_src), Ok(canon_dir)) = (fs::canonicalize(source), fs::canonicalize(dir))
    {
        return canon_dir.starts_with(&canon_src);
    }
    false
}

/// `dir/name`, or `dir/stem (2).ext` (or `dir/name (2)` for folders) if taken.
fn unique_path(dir: &Path, name: &OsStr, is_dir: bool) -> PathBuf {
    let candidate = dir.join(name);
    if fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }
    let name = name.to_string_lossy();
    let (stem, ext) = if is_dir {
        (name.as_ref(), "")
    } else {
        match name.rfind('.') {
            Some(dot) if dot > 0 => name.split_at(dot),
            _ => (name.as_ref(), ""),
        }
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|path| fs::symlink_metadata(path).is_err())
        .expect("some numbered name is free")
}

fn copy_into(source: &Path, dir: &Path, copied: &mut Copied) -> io::Result<PathBuf> {
    if is_inside(dir, source) {
        return Err(io::Error::other("can't copy a folder into itself"));
    }
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let is_dir = fs::symlink_metadata(source).is_ok_and(|m| m.is_dir());
    let target = unique_path(dir, name, is_dir);
    copy_fresh(source, &target, copied)?;
    Ok(target)
}

/// Copies `source` to `target`, a name `unique_path` just found free. If
/// the copy is cancelled part way, what it made there is removed: the name
/// was free a moment ago and creating it never replaces anything, so
/// whatever is there is this copy's.
fn copy_fresh(source: &Path, target: &Path, copied: &mut Copied) -> io::Result<()> {
    let result = copy_tree(source, target, copied);
    if let Err(e) = &result
        && is_cancel(e)
        && fs::symlink_metadata(target).is_ok()
    {
        let _ = remove(target);
    }
    result
}

/// Copies a file (keeping its dates and permissions) or a folder
/// recursively, counting what it copies in `copied`.
fn copy_tree(source: &Path, target: &Path, copied: &mut Copied) -> io::Result<()> {
    copied.check()?;
    let metadata = fs::symlink_metadata(source)?;
    if metadata.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), copied)?;
        }
        return Ok(());
    }
    if metadata.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, target)?;
        copied.file_done(0);
        return Ok(());
    }
    let cancel = copied.cancel.clone();
    gio::File::for_path(source)
        .copy(
            &gio::File::for_path(target),
            gio::FileCopyFlags::ALL_METADATA | gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
            Some(&cancel),
            Some(&mut |current, _| copied.report(current.max(0) as u64, false)),
        )
        .map_err(|e| {
            if e.matches(gio::IOErrorEnum::Cancelled) {
                cancelled()
            } else {
                io::Error::other(e.message().to_owned())
            }
        })?;
    copied.file_done(metadata.len());
    Ok(())
}

/// Moves `source` into `dir`. A move to another drive copies, then removes
/// the original once the copy is complete; `counted` says whether `source`
/// is in the copy's totals already.
fn move_into(source: &Path, dir: &Path, copied: &mut Copied, counted: bool) -> io::Result<PathBuf> {
    if is_inside(dir, source) {
        return Err(io::Error::other("can't move a folder into itself"));
    }
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let is_dir = fs::symlink_metadata(source).is_ok_and(|m| m.is_dir());
    let target = unique_path(dir, name, is_dir);
    match fs::rename(source, &target) {
        Ok(()) => Ok(target),
        // Another drive: copy, and remove the original only once that worked.
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            if !counted {
                let (files, bytes) = tally(&[source], copied.cancel, &|_| {});
                copied.add_totals(files, bytes);
            }
            copy_fresh(source, &target, copied)?;
            // Not cancellable from here: the copy is whole, and stopping
            // half way would leave half the original.
            remove(source)?;
            Ok(target)
        }
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Moves the most recently trashed item for each path back; returns those restored.
fn restore(paths: &[PathBuf]) -> Vec<PathBuf> {
    let trash = gio::File::for_uri("trash:///");
    let Ok(children) = trash.enumerate_children(
        "standard::name,trash::orig-path,trash::deletion-date",
        gio::FileQueryInfoFlags::NONE,
        None::<&gio::Cancellable>,
    ) else {
        return Vec::new();
    };
    let mut items: Vec<gio::FileInfo> = children.flatten().collect();
    items.sort_by_key(|info| {
        std::cmp::Reverse(
            info.attribute_string("trash::deletion-date")
                .unwrap_or_default(),
        )
    });
    let mut wanted: HashSet<&PathBuf> = paths.iter().collect();
    let mut restored = Vec::new();
    for info in items {
        let Some(original) = info.attribute_byte_string("trash::orig-path") else {
            continue;
        };
        let original = PathBuf::from(original.as_str());
        if !wanted.remove(&original) {
            continue;
        }
        let moved = trash.child(info.name()).move_(
            &gio::File::for_path(&original),
            gio::FileCopyFlags::NONE,
            None::<&gio::Cancellable>,
            None,
        );
        if moved.is_ok() {
            restored.push(original);
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_names_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("fastviz-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            unique_path(&dir, OsStr::new("a.jpg"), false),
            dir.join("a.jpg")
        );
        fs::write(dir.join("a.jpg"), b"x").unwrap();
        assert_eq!(
            unique_path(&dir, OsStr::new("a.jpg"), false),
            dir.join("a (2).jpg")
        );
        fs::write(dir.join("a (2).jpg"), b"x").unwrap();
        assert_eq!(
            unique_path(&dir, OsStr::new("a.jpg"), false),
            dir.join("a (3).jpg")
        );
        fs::write(dir.join(".hidden"), b"x").unwrap();
        assert_eq!(
            unique_path(&dir, OsStr::new(".hidden"), false),
            dir.join(".hidden (2)")
        );
        fs::create_dir(dir.join("2026.12 Trip")).unwrap();
        assert_eq!(
            unique_path(&dir, OsStr::new("2026.12 Trip"), true),
            dir.join("2026.12 Trip (2)")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_folders_never_replace() {
        let dir = std::env::temp_dir().join(format!("fastviz-new-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let create = |name: &str| {
            let (tx, rx) = async_channel::unbounded();
            let cancel = gio::Cancellable::new();
            let (done, _) = run(Op::NewFolder(dir.clone(), name.to_owned()), &tx, &cancel);
            let added: Vec<PathBuf> = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|report| match report {
                    Report::Added(entry) => Some(entry.path),
                    _ => None,
                })
                .collect();
            (done, added)
        };
        assert_eq!(create("New Folder"), (1, vec![dir.join("New Folder")]));
        assert_eq!(create("New Folder"), (1, vec![dir.join("New Folder (2)")]));
        assert!(dir.join("New Folder (2)").is_dir());
        fs::write(dir.join("taken"), b"x").unwrap();
        assert_eq!(create("taken"), (1, vec![dir.join("taken (2)")]));
        assert_eq!(fs::read(dir.join("taken")).unwrap(), b"x");
        assert_eq!(create("missing/inner").0, 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs `f` with a progress counter that reports into `reports`.
    fn with_copied<T>(
        cancel: &gio::Cancellable,
        reports: &mut Vec<Report>,
        f: impl FnOnce(&mut Copied) -> T,
    ) -> T {
        let collected = std::cell::RefCell::new(Vec::new());
        let send = |report| collected.borrow_mut().push(report);
        let mut copied = Copied::new(cancel, &send, 1, 0);
        copied.every = Duration::ZERO;
        let result = f(&mut copied);
        reports.extend(collected.into_inner());
        result
    }

    #[test]
    fn copy_and_move_folders() {
        let root = std::env::temp_dir().join(format!("fastviz-ops-{}", std::process::id()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("inner/photo.jpg"), b"jpeg").unwrap();
        fs::write(src.join("notes.txt"), b"hello").unwrap();

        let cancel = gio::Cancellable::new();
        let none = &mut Vec::new();
        let counted = tally(&[src.as_path()], &cancel, &|_| {});
        assert_eq!(counted, (2, 9));

        let mut reports = Vec::new();
        let (copied, files, bytes) = with_copied(&cancel, &mut reports, |c| {
            let target = copy_into(&src, &dst, c).unwrap();
            (target, c.files, c.bytes)
        });
        assert_eq!(fs::read(copied.join("inner/photo.jpg")).unwrap(), b"jpeg");
        assert_eq!((files, bytes), (2, 9));
        assert!(
            reports
                .iter()
                .any(|r| matches!(r, Report::Copied { files: 2, bytes: 9 }))
        );
        let again = with_copied(&cancel, none, |c| copy_into(&src, &dst, c)).unwrap();
        assert_eq!(again, dst.join("src (2)"));
        assert!(with_copied(&cancel, none, |c| copy_into(&src, &src.join("inner"), c)).is_err());

        let moved = with_copied(&cancel, none, |c| {
            move_into(&src, &dst.join("src (2)"), c, false)
        })
        .unwrap();
        assert!(!src.exists() && moved.join("inner/photo.jpg").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cancelled_copies_leave_nothing_behind() {
        let root = std::env::temp_dir().join(format!("fastviz-cancel-{}", std::process::id()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        for i in 0..5 {
            fs::write(src.join(format!("{i}.jpg")), b"jpeg").unwrap();
        }
        // Cancelled after the second file: the half-copied folder goes.
        let cancel = gio::Cancellable::new();
        let stopper = cancel.clone();
        let send = move |report| {
            if let Report::Copied { files: 2.., .. } = report {
                stopper.cancel();
            }
        };
        let mut copied = Copied::new(&cancel, &send, 5, 20);
        copied.every = Duration::ZERO;
        let result = copy_into(&src, &dst, &mut copied);
        assert!(result.as_ref().is_err_and(is_cancel));
        assert_eq!(copied.files, 2);
        assert!(!dst.join("src").exists());
        assert_eq!(fs::read_dir(&src).unwrap().count(), 5);

        // A move cancelled before it starts leaves the original where it was.
        let cancel = gio::Cancellable::new();
        cancel.cancel();
        let (tx, _rx) = async_channel::unbounded();
        assert_eq!(
            run(Op::Move(vec![src.clone()], dst.clone()), &tx, &cancel),
            (0, true)
        );
        assert!(src.join("0.jpg").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn drives_are_left_alone() {
        assert_eq!(
            unescape(br"/media/k/My\040Drive"),
            Path::new("/media/k/My Drive")
        );
        assert_eq!(unescape(br"/a\b"), Path::new(r"/a\b"));
        let drives = mount_points();
        assert!(drives.iter().any(|m| m == Path::new("/proc")));
        assert!(check_no_drive(Path::new("/proc"), &drives).is_err());
        assert!(check_no_drive(Path::new("/"), &drives).is_err());
        let dir = std::env::temp_dir().join(format!("fastviz-drive-{}", std::process::id()));
        assert!(check_no_drive(&dir, &drives).is_ok());

        // Symlinked ancestor into a real folder containing a mountpoint is caught,
        // while copying a folder into itself through a symlink is refused.
        let root = std::env::temp_dir().join(format!("fastviz-symlink-{}", std::process::id()));
        let real_src = root.join("src");
        let sub = real_src.join("sub");
        let link = root.join("link");
        fs::create_dir_all(&sub).unwrap();
        std::os::unix::fs::symlink(&real_src, &link).unwrap();
        let cancel = gio::Cancellable::new();
        assert!(
            with_copied(&cancel, &mut Vec::new(), |c| copy_into(
                &real_src,
                &link.join("sub"),
                c
            ))
            .is_err()
        );
        assert!(check_no_drive(&link.join("sub"), std::slice::from_ref(&sub)).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
