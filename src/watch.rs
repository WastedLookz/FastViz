//! Watching the open folder for changes made by other apps: a screenshot
//! saved into it, files copied in or deleted in the file manager.
//!
//! GIO's directory monitor (inotify) reports events; this collects the
//! paths they name and hands them over in batches once they settle. A file
//! being written waits for its "changes done" event (written and closed, or
//! GIO's own timeout), so a half-written file isn't thumbnailed. What
//! actually changed is for the caller to find out (one stat per path): the
//! events only say where to look.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gio, glib};

/// Quiet time after the last event before a batch goes out.
const QUIET: Duration = Duration::from_millis(150);
/// Longest a settled path waits while events keep coming (a big copy).
const MAX_WAIT: Duration = Duration::from_secs(1);
/// A file still being written is checked again this often.
const RECHECK: Duration = Duration::from_millis(500);
/// A file with no "done" event this long after its last event is taken as it is.
const STALE: Duration = Duration::from_secs(3);

pub struct FolderWatch {
    monitor: gio::FileMonitor,
    state: Rc<State>,
}

struct State {
    dir: PathBuf,
    /// Paths with news: whether each has settled, and its last event.
    pending: RefCell<HashMap<PathBuf, (bool, Instant)>>,
    timer: RefCell<Option<glib::SourceId>>,
    /// When the oldest settled path not yet handed over arrived.
    first: Cell<Option<Instant>>,
    on_change: Box<dyn Fn(Vec<PathBuf>)>,
}

impl FolderWatch {
    /// Watches `dir`; `on_change` gets the paths in it that may have been
    /// added, changed or removed. `None` if the folder can't be watched.
    pub fn new(dir: &Path, on_change: impl Fn(Vec<PathBuf>) + 'static) -> Option<Self> {
        let monitor = gio::File::for_path(dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            .inspect_err(|e| crate::trace!("watch: can't watch {}: {e}", dir.display()))
            .ok()?;
        let state = Rc::new(State {
            dir: dir.to_owned(),
            pending: RefCell::default(),
            timer: RefCell::default(),
            first: Cell::new(None),
            on_change: Box::new(on_change),
        });
        let weak = Rc::downgrade(&state);
        monitor.connect_changed(move |_, file, other, event| {
            if let Some(state) = weak.upgrade() {
                state.event(file, other, event);
            }
        });
        Some(Self { monitor, state })
    }
}

impl Drop for FolderWatch {
    fn drop(&mut self) {
        self.monitor.cancel();
        if let Some(timer) = self.state.timer.take() {
            timer.remove();
        }
    }
}

impl State {
    fn event(
        self: &Rc<Self>,
        file: &gio::File,
        other: Option<&gio::File>,
        event: gio::FileMonitorEvent,
    ) {
        use gio::FileMonitorEvent as E;
        let noted = match event {
            // Being written: wait for it to be done.
            E::Created | E::Changed => self.note(file, false),
            E::ChangesDoneHint | E::AttributeChanged | E::Deleted | E::MovedIn | E::MovedOut => {
                self.note(file, true)
            }
            // Within the folder: the old name is gone, the new one complete.
            E::Renamed => {
                let a = self.note(file, true);
                let b = other.is_some_and(|other| self.note(other, true));
                a || b
            }
            _ => return,
        };
        if noted {
            self.schedule();
        }
    }

    fn note(&self, file: &gio::File, settled: bool) -> bool {
        let Some(path) = file.path() else {
            return false;
        };
        // Only the folder's own entries (not the folder itself).
        if path.parent() != Some(self.dir.as_path()) {
            return false;
        }
        let now = Instant::now();
        if settled && self.first.get().is_none() {
            self.first.set(Some(now));
        }
        // A "changed" after "done" means it is being written again.
        self.pending.borrow_mut().insert(path, (settled, now));
        true
    }

    /// Hands over the settled paths once events pause (or after `MAX_WAIT`).
    fn schedule(self: &Rc<Self>) {
        match self.first.get() {
            Some(first) => self.arm(QUIET.min(MAX_WAIT.saturating_sub(first.elapsed()))),
            // Keep an already-running recheck timer so continuous writes to
            // one file don't starve STALE expiry for other pending paths.
            None if self.timer.borrow().is_none() => self.arm(RECHECK),
            None => {}
        }
    }

    fn arm(self: &Rc<Self>, delay: Duration) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(state) = weak.upgrade() {
                // It has fired: forget it without removing it.
                state.timer.replace(None);
                state.flush();
            }
        });
        self.timer.replace(Some(timer));
    }

    fn flush(self: &Rc<Self>) {
        self.first.set(None);
        let mut ready = Vec::new();
        let waiting = {
            let mut pending = self.pending.borrow_mut();
            pending.retain(|path, (settled, last)| {
                let take = *settled || last.elapsed() >= STALE;
                if take {
                    ready.push(path.clone());
                }
                !take
            });
            !pending.is_empty()
        };
        if waiting {
            self.arm(RECHECK);
        }
        if !ready.is_empty() {
            crate::trace!("watch: {} paths changed", ready.len());
            (self.on_change)(ready);
        }
    }
}
