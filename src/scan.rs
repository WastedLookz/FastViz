//! Folder scan on a worker thread.
//!
//! One `getdents` pass reads names and types (d_type), then each entry gets
//! one `statx`, relative to the open directory. Folders and every file are
//! listed; media is recognized by extension, and files without one are
//! sniffed. Metadata already in the cache is attached up front, so a warm
//! folder can sort by date taken or dimensions from the start.
//!
//! The grid shouldn't keep re-sorting while a folder comes in (items
//! dealt out, then shuffled into place). A folder seen before is shown at
//! once from its saved listing, and the scan then sends only what differs.
//! A new folder is held back until its scan is done, or for `HOLD` if that
//! takes longer, and then comes in a few large batches.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cache;
use crate::decode;
use crate::media::{self, Kind, Meta};

pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    /// Lowercased name, the natural-sort key.
    pub key: String,
    pub size: u64,
    /// Modification time, seconds since the epoch.
    pub mtime: i64,
    pub kind: Kind,
    /// From the extension (or sniffed, for files without one).
    pub format: &'static str,
    /// MIME type for non-media entries, used to pick their icon.
    pub content_type: Option<String>,
    /// Cached metadata, if this version of the file was seen before.
    pub meta: Option<Meta>,
    /// The current decoder already failed on this version of the file.
    pub failed: bool,
}

impl Entry {
    /// What tells one version of an entry from another.
    pub fn signature(&self) -> (Kind, i64, u64, &'static str) {
        (self.kind, self.mtime, self.size, self.format)
    }
}

pub enum ScanMsg {
    /// The folder as it was last listed, shown while the scan checks it.
    Listing(Vec<Entry>),
    /// The folder is open: changes to it from now on are the watcher's.
    Opened,
    Batch(Vec<Entry>),
    /// What the scan found different from the `Listing`: entries new or
    /// changed (replacing the item with their path), and paths gone.
    Changes {
        found: Vec<Entry>,
        gone: Vec<PathBuf>,
    },
    Done(Result<(), String>),
}

/// A running scan. Dropping it cancels the worker.
pub struct Scan {
    pub rx: async_channel::Receiver<ScanMsg>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Batches of the subfolder search.
const FLUSH_INTERVAL: Duration = Duration::from_millis(40);
/// A folder without a saved listing appears once its scan is done, or after
/// this long with what is there by then (a cold folder on the slow drives
/// can take seconds: 6,700 files on NTFS-3G in 2.1 s).
const HOLD: Duration = Duration::from_millis(400);
/// After `HOLD`, the rest comes in batches this far apart: each one
/// re-sorts the grid.
const SLOW_FLUSH: Duration = Duration::from_secs(1);
/// First byte of an encoded listing; change it with the format.
const LISTING_VERSION: u8 = 1;

pub fn start(dir: PathBuf, show_hidden: bool) -> Scan {
    let (tx, rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::Builder::new()
        .name("scan".into())
        .spawn(move || {
            let started = Instant::now();
            let result = run(&dir, show_hidden, &flag, &tx);
            crate::trace!(
                "scan worker finished in {:.1} ms",
                started.elapsed().as_secs_f64() * 1e3
            );
            if !flag.load(Ordering::Relaxed) {
                let _ = tx.send_blocking(ScanMsg::Done(result));
            }
        })
        .expect("failed to spawn scan thread");
    Scan { rx, cancel }
}

fn run(
    dir: &Path,
    show_hidden: bool,
    cancel: &AtomicBool,
    tx: &async_channel::Sender<ScanMsg>,
) -> Result<(), String> {
    let started = Instant::now();
    let conn = cache::open().ok();
    let known = conn
        .as_ref()
        .and_then(|conn| cache::folder(conn, dir).ok())
        .unwrap_or_default();
    // Before the folder is opened: shown even while a sleeping drive spins up.
    let mut listed = conn
        .as_ref()
        .and_then(|conn| cache::listing(conn, dir, show_hidden))
        .and_then(|data| decode_listing(dir, &data))
        .map(|mut entries| {
            attach_known(&mut entries, &known);
            let signatures: HashMap<OsString, (bool, i64, u64)> = entries
                .iter()
                .filter_map(|e| {
                    Some((
                        e.path.file_name()?.to_os_string(),
                        (e.kind == Kind::Folder, e.mtime, e.size),
                    ))
                })
                .collect();
            crate::trace!(
                "scan: {} items listed from the cache after {:.1} ms",
                entries.len(),
                started.elapsed().as_secs_f64() * 1e3
            );
            let _ = tx.send_blocking(ScanMsg::Listing(entries));
            signatures
        });
    drop(conn);

    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
    if tx.send_blocking(ScanMsg::Opened).is_err() {
        return Ok(());
    }
    let mut batch = Vec::new();
    let mut last_flush: Option<Instant> = None;

    for dirent in entries {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Ok(dirent) = dirent else { continue };
        let file_name = dirent.file_name();
        let name = file_name.to_string_lossy();
        if !show_hidden && is_hidden(&name) {
            continue;
        }
        let Ok(file_type) = dirent.file_type() else {
            continue;
        };
        let metadata = if file_type.is_symlink() {
            fs::metadata(dirent.path())
        } else {
            dirent.metadata()
        };
        let Ok(metadata) = metadata else { continue };
        let is_dir = metadata.is_dir();
        if !is_dir && !metadata.is_file() {
            continue;
        }
        // Warm folder: skip building `Entry` (lowercasing, MIME guess, sniffing)
        // for items whose kind, mtime and size still match the cached listing.
        if let Some(map) = listed.as_mut() {
            let size = if is_dir { 0 } else { metadata.len() };
            if map.remove(&file_name) == Some((is_dir, metadata.mtime(), size)) {
                continue;
            }
        }
        let path = dirent.path();
        let Some(entry) = make_entry(path, name.into_owned(), &metadata) else {
            continue;
        };
        batch.push(entry);

        // Without a listing on screen, show what there is once the hold is up.
        let due = match last_flush {
            None => started.elapsed() >= HOLD,
            Some(last) => last.elapsed() >= SLOW_FLUSH,
        };
        if listed.is_none() && due {
            attach_known(&mut batch, &known);
            if tx
                .send_blocking(ScanMsg::Batch(std::mem::take(&mut batch)))
                .is_err()
            {
                return Ok(());
            }
            last_flush = Some(Instant::now());
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    attach_known(&mut batch, &known);
    match listed {
        Some(listed) => {
            let found = batch;
            let gone: Vec<PathBuf> = listed.into_keys().map(|name| dir.join(name)).collect();
            crate::trace!(
                "scan: {} new or changed, {} gone since the listing",
                found.len(),
                gone.len()
            );
            if !found.is_empty() || !gone.is_empty() {
                let _ = tx.send_blocking(ScanMsg::Changes { found, gone });
            }
        }
        None if !batch.is_empty() => {
            let _ = tx.send_blocking(ScanMsg::Batch(batch));
        }
        None => {}
    }
    Ok(())
}

/// Adds what the cache knows about each entry's current version.
fn attach_known(entries: &mut [Entry], known: &HashMap<PathBuf, (i64, u64, cache::Known)>) {
    for entry in entries {
        if let Some((_, _, known)) = known
            .get(&entry.path)
            .filter(|(m, s, _)| (*m, *s) == (entry.mtime, entry.size))
        {
            entry.meta = known.meta;
            entry.failed = known.failed;
        }
    }
}

/// A folder's entries in the form `cache::listing` keeps: per entry its
/// kind, date, size, name and format.
pub fn encode_listing<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<u8> {
    let iter = entries.into_iter();
    let mut data = Vec::with_capacity(iter.size_hint().0.saturating_mul(36) + 1);
    data.push(LISTING_VERSION);
    for entry in iter {
        let Some(name) = entry.path.file_name() else {
            continue;
        };
        let name = name.as_bytes();
        let Ok(name_len) = u16::try_from(name.len()) else {
            continue;
        };
        let format = if entry.kind.is_media() {
            entry.format.as_bytes()
        } else {
            &[]
        };
        data.push(entry.kind as u8);
        data.extend_from_slice(&entry.mtime.to_le_bytes());
        data.extend_from_slice(&entry.size.to_le_bytes());
        data.extend_from_slice(&name_len.to_le_bytes());
        data.extend_from_slice(name);
        data.push(format.len().min(255) as u8);
        data.extend_from_slice(&format[..format.len().min(255)]);
    }
    data
}

/// The entries of `dir` from `encode_listing`; `None` if `data` isn't one.
pub fn decode_listing(dir: &Path, data: &[u8]) -> Option<Vec<Entry>> {
    let (&version, mut rest) = data.split_first()?;
    if version != LISTING_VERSION {
        return None;
    }
    let mut take = |n: usize| -> Option<&[u8]> {
        let (head, tail) = rest.split_at_checked(n)?;
        rest = tail;
        Some(head)
    };
    let mut entries = Vec::with_capacity(data.len() / 24);
    while let Some(&[kind]) = take(1) {
        let kind = *Kind::ALL.get(usize::from(kind))?;
        let mtime = i64::from_le_bytes(take(8)?.try_into().ok()?);
        let size = u64::from_le_bytes(take(8)?.try_into().ok()?);
        let name_len = u16::from_le_bytes(take(2)?.try_into().ok()?);
        let file_name = OsStr::from_bytes(take(name_len.into())?);
        let format_len = take(1)?[0];
        let format = std::str::from_utf8(take(format_len.into())?).ok()?;
        let name = file_name.to_string_lossy().into_owned();
        let format = match kind {
            Kind::Folder => "Folder",
            Kind::Other => media::other_label(&name),
            Kind::Image | Kind::Video => media::format_label(format),
        };
        entries.push(Entry {
            path: dir.join(file_name),
            key: name.to_lowercase(),
            size,
            mtime,
            kind,
            format,
            content_type: content_type(kind, &name),
            name,
            meta: None,
            failed: false,
        });
    }
    Some(entries)
}

/// Searches below `dir` for names containing `needle` (lowercase), on a
/// worker. Reports matches in subfolders only (the folder's own items are
/// already listed); doesn't follow symlinks or enter other filesystems.
pub fn search(dir: PathBuf, needle: String, show_hidden: bool) -> Scan {
    use std::os::unix::fs::MetadataExt as _;
    let (tx, rx) = async_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::Builder::new()
        .name("search".into())
        .spawn(move || {
            let device = fs::metadata(&dir).map(|m| m.dev()).ok();
            let mut pending = vec![dir.clone()];
            let mut batch = Vec::new();
            let mut last_flush = Instant::now();
            while let Some(folder) = pending.pop() {
                let Ok(entries) = fs::read_dir(&folder) else {
                    continue;
                };
                for dirent in entries.flatten() {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let file_name = dirent.file_name();
                    let name = file_name.to_string_lossy();
                    if !show_hidden && is_hidden(&name) {
                        continue;
                    }
                    let Ok(file_type) = dirent.file_type() else {
                        continue;
                    };
                    let is_dir = file_type.is_dir();
                    let wanted = folder != dir && contains_lowercased(&name, &needle);
                    if !is_dir && !wanted {
                        continue;
                    }
                    let metadata = if !is_dir && file_type.is_symlink() {
                        fs::metadata(dirent.path())
                    } else {
                        dirent.metadata()
                    };
                    let Ok(metadata) = metadata else {
                        continue;
                    };
                    if is_dir && Some(metadata.dev()) == device {
                        pending.push(dirent.path());
                    }
                    if wanted
                        && let Some(entry) = make_entry(dirent.path(), name.into_owned(), &metadata)
                    {
                        batch.push(entry);
                    }
                }
                if !batch.is_empty() && last_flush.elapsed() >= FLUSH_INTERVAL {
                    let full = std::mem::take(&mut batch);
                    if tx.send_blocking(ScanMsg::Batch(full)).is_err() {
                        return;
                    }
                    last_flush = Instant::now();
                }
            }
            if !batch.is_empty() {
                let _ = tx.send_blocking(ScanMsg::Batch(batch));
            }
            if !flag.load(Ordering::Relaxed) {
                let _ = tx.send_blocking(ScanMsg::Done(Ok(())));
            }
        })
        .expect("failed to spawn search thread");
    Scan { rx, cancel }
}

/// Case-insensitive substring check where `needle` is already lowercased;
/// avoids allocating for the common ASCII case.
fn contains_lowercased(haystack: &str, needle: &str) -> bool {
    if haystack.is_ascii() && needle.is_ascii() {
        let (h, n) = (haystack.as_bytes(), needle.as_bytes());
        return n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle)
}

/// The entry for one path, e.g. a file just pasted or renamed.
pub fn entry_for(path: &Path) -> Option<Entry> {
    let metadata = fs::metadata(path).ok()?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    make_entry(path.to_owned(), name, &metadata)
}

/// Classifies a folder or file; `None` for sockets, devices and such.
fn make_entry(path: PathBuf, name: String, metadata: &fs::Metadata) -> Option<Entry> {
    let (kind, format) = if metadata.is_dir() {
        (Kind::Folder, "Folder")
    } else if !metadata.is_file() {
        return None;
    } else if let Some(media) = media::classify(&name) {
        media
    } else if let Some(sniffed) = (!name.contains('.')).then(|| sniff_file(&path)).flatten() {
        sniffed
    } else {
        (Kind::Other, media::other_label(&name))
    };
    let content_type = content_type(kind, &name);
    Some(Entry {
        key: name.to_lowercase(),
        size: if kind == Kind::Folder {
            0
        } else {
            metadata.len()
        },
        mtime: metadata.mtime(),
        path,
        name,
        kind,
        format,
        content_type,
        meta: None,
        failed: false,
    })
}

/// The MIME type that picks a folder's or other file's icon.
fn content_type(kind: Kind, name: &str) -> Option<String> {
    match kind {
        Kind::Folder => Some("inode/directory".to_owned()),
        Kind::Other => Some(gtk::gio::content_type_guess(Some(name), None).0.to_string()),
        _ => None,
    }
}

/// Recognizes images saved without an extension from their first bytes.
fn sniff_file(path: &Path) -> Option<(Kind, &'static str)> {
    let mut head = [0u8; 64];
    let len = fs::File::open(path).ok()?.read(&mut head).ok()?;
    decode::sniff(&head[..len]).map(|format| (Kind::Image, format))
}

/// Dot-files, plus the Windows system folders every NTFS drive carries.
pub fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
        || name.eq_ignore_ascii_case("$RECYCLE.BIN")
        || name == "System Volume Information"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(dir: &Path, name: &str, kind: Kind, format: &'static str) -> Entry {
        Entry {
            path: dir.join(name),
            name: name.to_owned(),
            key: name.to_lowercase(),
            size: 1234,
            mtime: 1_700_000_000,
            kind,
            format,
            content_type: content_type(kind, name),
            meta: None,
            failed: false,
        }
    }

    #[test]
    fn listing_round_trip() {
        let dir = Path::new("/media/x/Photos");
        let entries = vec![
            entry(dir, "Sub", Kind::Folder, "Folder"),
            entry(dir, "IMG_1.JPG", Kind::Image, "JPEG"),
            // Sniffed: the format isn't the extension's.
            entry(dir, "noext", Kind::Image, "PNG"),
            entry(dir, "clip.mov", Kind::Video, "MOV"),
            entry(dir, "notes.pdf", Kind::Other, "PDF"),
            entry(dir, "Ünïcödé 名前.webp", Kind::Image, "WebP"),
        ];
        let data = encode_listing(&entries);
        let decoded = decode_listing(dir, &data).expect("decodes");
        assert_eq!(decoded.len(), entries.len());
        for (a, b) in entries.iter().zip(&decoded) {
            assert_eq!(a.path, b.path);
            assert_eq!(a.name, b.name);
            assert_eq!(a.key, b.key);
            assert_eq!(a.signature(), b.signature());
            assert_eq!(a.content_type, b.content_type);
        }
        // Truncated or of another version: not used.
        assert!(decode_listing(dir, &data[..data.len() - 1]).is_none());
        assert!(decode_listing(dir, &[LISTING_VERSION + 1]).is_none());
        assert_eq!(
            decode_listing(dir, &[LISTING_VERSION]).map(|e| e.len()),
            Some(0)
        );
    }
}
