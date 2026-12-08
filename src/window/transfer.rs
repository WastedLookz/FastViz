//! Copies, moves and deletions in progress, at the left of the status bar:
//! what is being done, how far along (files, bytes, a bar), the time left,
//! and a button to cancel. The window asks before quitting while one runs.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use super::group_digits;

/// Quick jobs finish without showing up.
const SHOW_AFTER: Duration = Duration::from_millis(500);

/// The copy rate is measured over this much recent time, so the estimate
/// follows a drive that slows down (a full write cache, small files).
const RATE_WINDOW: Duration = Duration::from_secs(10);

/// No estimate before the copy has run this long.
const FIRST_ESTIMATE: Duration = Duration::from_secs(2);

/// Least time between updates of the status bar from reports.
const REFRESH_EVERY: Duration = Duration::from_millis(200);

/// How often the status bar is updated anyway while a job runs.
const TICK: Duration = Duration::from_millis(250);

/// What a transfer has done so far, from its reports.
#[derive(Default)]
pub(super) struct Progress {
    /// Counting what is to be copied: files and bytes so far.
    preparing: Option<(u64, u64)>,
    /// Files and bytes to copy, once counted.
    totals: Option<(u64, u64)>,
    /// Files and bytes copied.
    copied: (u64, u64),
    /// The item in hand (index, count, name).
    item: (usize, usize, String),
    /// (time, bytes copied) over the last `RATE_WINDOW`.
    samples: VecDeque<(Instant, u64)>,
    copy_started: Option<Instant>,
    cancelling: bool,
}

impl Progress {
    pub fn preparing(&mut self, files: u64, bytes: u64) {
        self.preparing = Some((files, bytes));
    }

    pub fn totals(&mut self, files: u64, bytes: u64, now: Instant) {
        self.totals = Some((files, bytes));
        if self.copy_started.is_none() {
            self.copy_started = Some(now);
            self.samples.push_back((now, self.copied.1));
        }
    }

    pub fn copied(&mut self, files: u64, bytes: u64, now: Instant) {
        self.copied = (files, bytes);
        self.samples.push_back((now, bytes));
        // Keep one sample from before the window, so it always spans it.
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|&(time, _)| now.duration_since(time) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    pub fn item(&mut self, done: usize, total: usize, name: String) {
        self.item = (done, total, name);
    }

    /// Bytes to copy are known (not just items to rename or delete).
    fn copying(&self) -> Option<(u64, u64)> {
        self.totals.filter(|&(files, _)| files > 0)
    }

    /// How far along, 0 to 1, if known.
    pub fn fraction(&self) -> Option<f64> {
        let (done, total, _) = self.item;
        let fraction = match self.copying() {
            Some((_, bytes)) if bytes > 0 => self.copied.1 as f64 / bytes as f64,
            Some((files, _)) => self.copied.0 as f64 / files as f64,
            None if self.preparing.is_some() => return None,
            None if total > 1 => done as f64 / total as f64,
            None => return None,
        };
        Some(fraction.clamp(0.0, 1.0))
    }

    /// Time left at the recent copy rate.
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        let (_, total) = self.copying()?;
        let started = self.copy_started?;
        if total == 0 || now.duration_since(started) < FIRST_ESTIMATE {
            return None;
        }
        let &(since, bytes_then) = self.samples.front()?;
        let span = now.duration_since(since).as_secs_f64();
        if span < 1.0 {
            return None;
        }
        let rate = self.copied.1.saturating_sub(bytes_then) as f64 / span;
        if rate <= 0.0 {
            return None;
        }
        let left = total.saturating_sub(self.copied.1) as f64 / rate;
        Some(Duration::from_secs_f64(left.min(1e7)))
    }

    /// "Copying 37 of 1,234 files · 1.2 GB of 4.5 GB · 3 minutes left".
    pub fn text(&self, verb: &str, now: Instant) -> String {
        if self.cancelling {
            return "Cancelling…".to_owned();
        }
        let (done, total, name) = &self.item;
        let Some((files, bytes)) = self.copying() else {
            if let Some((files, bytes)) = self.preparing {
                return format!(
                    "Preparing… {} ({})",
                    plural(files, "file", "files"),
                    glib::format_size(bytes)
                );
            }
            return if *total > 1 {
                format!("{verb} {} of {total} items…", done + 1)
            } else {
                format!("{verb} “{name}”…")
            };
        };
        let mut parts = vec![if *total <= 1 && files == 1 {
            format!("{verb} “{name}”")
        } else {
            format!(
                "{verb} {} of {} files",
                group_digits((self.copied.0 + 1).min(files)),
                group_digits(files)
            )
        }];
        if bytes > 0 {
            parts.push(format!(
                "{} of {}",
                glib::format_size(self.copied.1.min(bytes)),
                glib::format_size(bytes)
            ));
        }
        if let Some(left) = self.remaining(now) {
            parts.push(remaining_text(left));
        }
        parts.join(" · ")
    }
}

/// "45 seconds left", "3 minutes left", "1 hour 20 minutes left".
fn remaining_text(left: Duration) -> String {
    let secs = left.as_secs_f64().ceil() as u64;
    if secs < 10 {
        return "a few seconds left".to_owned();
    }
    if secs < 55 {
        return format!("{} seconds left", secs.div_ceil(5) * 5);
    }
    if secs < 3570 {
        let minutes = (secs + 30) / 60;
        return format!("{} left", plural(minutes.max(1), "minute", "minutes"));
    }
    // Hours and minutes to the nearest 5.
    let rounded = (secs + 150) / 300 * 300;
    let (hours, minutes) = (rounded / 3600, rounded % 3600 / 60);
    let hours = plural(hours, "hour", "hours");
    if minutes == 0 {
        format!("{hours} left")
    } else {
        format!("{hours} {minutes} minutes left")
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", group_digits(n), if n == 1 { one } else { many })
}

/// One running copy, move or deletion.
pub(super) struct Transfer {
    /// "Copying", "Moving", "Deleting", "Moving to Trash".
    pub verb: &'static str,
    pub progress: RefCell<Progress>,
    cancel: gio::Cancellable,
    started: Instant,
}

impl Transfer {
    fn cancel(&self) {
        self.progress.borrow_mut().cancelling = true;
        self.cancel.cancel();
    }
}

/// The transfers in the status bar.
pub(super) struct Transfers {
    pub widget: gtk::Box,
    label: gtk::Label,
    bar: gtk::ProgressBar,
    list: RefCell<Vec<Rc<Transfer>>>,
    refreshed: Cell<Option<Instant>>,
}

impl Transfers {
    pub fn new() -> Rc<Self> {
        let label = gtk::Label::builder().xalign(0.0).build();
        let bar = gtk::ProgressBar::builder()
            .width_request(120)
            .valign(gtk::Align::Center)
            .pulse_step(0.1)
            .build();
        let cancel = gtk::Button::builder()
            .icon_name("process-stop-symbolic")
            .tooltip_text("Cancel")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular", "fv-transfer-cancel"])
            .build();
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .visible(false)
            .build();
        widget.append(&label);
        widget.append(&bar);
        widget.append(&cancel);
        widget.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let this = Rc::new(Self {
            widget,
            label,
            bar,
            list: RefCell::default(),
            refreshed: Cell::new(None),
        });
        cancel.connect_clicked(glib::clone!(
            #[weak]
            this,
            move |_| {
                if let Some(transfer) = this.shown(Instant::now()) {
                    transfer.cancel();
                    this.refresh(true);
                }
            }
        ));
        this
    }

    /// Starts showing a job that `cancel` stops.
    pub fn add(self: &Rc<Self>, verb: &'static str, cancel: gio::Cancellable) -> Rc<Transfer> {
        let transfer = Rc::new(Transfer {
            verb,
            progress: RefCell::default(),
            cancel,
            started: Instant::now(),
        });
        let first = self.list.borrow().is_empty();
        self.list.borrow_mut().push(transfer.clone());
        if first {
            // While any job runs: shows it once it has run `SHOW_AFTER`,
            // moves the bar when how far along isn't known, and keeps the
            // time left current when a drive stalls.
            glib::timeout_add_local(
                TICK,
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    #[upgrade_or]
                    glib::ControlFlow::Break,
                    move || {
                        this.refresh(true);
                        if this.is_busy() {
                            glib::ControlFlow::Continue
                        } else {
                            glib::ControlFlow::Break
                        }
                    }
                ),
            );
        }
        transfer
    }

    pub fn remove(&self, transfer: &Rc<Transfer>) {
        self.list.borrow_mut().retain(|t| !Rc::ptr_eq(t, transfer));
        self.refresh(true);
    }

    pub fn is_busy(&self) -> bool {
        !self.list.borrow().is_empty()
    }

    pub fn cancel_all(&self) {
        for transfer in self.list.borrow().iter() {
            transfer.cancel();
        }
        self.refresh(true);
    }

    /// The verb and status line of the job shown (or the first one).
    pub fn summary(&self) -> Option<(&'static str, String)> {
        let now = Instant::now();
        let first = self.list.borrow().first().cloned();
        let transfer = self.shown(now).or(first)?;
        let text = transfer.progress.borrow().text(transfer.verb, now);
        Some((transfer.verb, text))
    }

    /// The job in the status bar: the oldest that has run long enough to
    /// show, or one being cancelled.
    fn shown(&self, now: Instant) -> Option<Rc<Transfer>> {
        self.list
            .borrow()
            .iter()
            .find(|t| now.duration_since(t.started) >= SHOW_AFTER || t.progress.borrow().cancelling)
            .cloned()
    }

    /// Brings the status bar up to date; without `now`, at most every
    /// `REFRESH_EVERY`.
    pub fn refresh(&self, now: bool) {
        let time = Instant::now();
        if !now
            && self
                .refreshed
                .get()
                .is_some_and(|last| time.duration_since(last) < REFRESH_EVERY)
        {
            return;
        }
        self.refreshed.set(Some(time));
        let Some(transfer) = self.shown(time) else {
            self.widget.set_visible(false);
            return;
        };
        let progress = transfer.progress.borrow();
        let mut text = progress.text(transfer.verb, time);
        let others = self.list.borrow().len() - 1;
        if others > 0 {
            text.push_str(&format!(" (and {others} more)"));
        }
        self.label.set_text(&text);
        match progress.fraction() {
            Some(fraction) => self.bar.set_fraction(fraction),
            None => self.bar.pulse(),
        }
        self.widget.set_visible(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_left() {
        assert_eq!(remaining_text(Duration::from_secs(3)), "a few seconds left");
        assert_eq!(remaining_text(Duration::from_secs(31)), "35 seconds left");
        assert_eq!(remaining_text(Duration::from_secs(58)), "1 minute left");
        assert_eq!(remaining_text(Duration::from_secs(150)), "3 minutes left");
        assert_eq!(remaining_text(Duration::from_secs(3600)), "1 hour left");
        assert_eq!(
            remaining_text(Duration::from_secs(4790)),
            "1 hour 20 minutes left"
        );
    }

    #[test]
    fn estimates_from_the_recent_rate() {
        let start = Instant::now();
        let at = |secs: f64| start + Duration::from_secs_f64(secs);
        let mut progress = Progress::default();
        progress.preparing(10, 1000);
        assert_eq!(progress.fraction(), None);
        assert_eq!(
            progress.text("Copying", at(0.0)),
            "Preparing… 10 files (1.0\u{a0}kB)"
        );
        progress.totals(100, 1_000_000_000, at(0.0));
        progress.item(0, 1, "Trip".into());
        // 10 MB/s for 5 s: 950 MB to go is 95 s.
        for s in 1..=5 {
            progress.copied(s * 2, s * 10_000_000, at(s as f64));
        }
        assert_eq!(progress.fraction(), Some(0.05));
        let left = progress.remaining(at(5.0)).unwrap().as_secs_f64();
        assert!((left - 95.0).abs() < 0.01, "{left}");
        assert_eq!(
            progress.text("Copying", at(5.0)),
            "Copying 11 of 100 files · 50.0\u{a0}MB of 1.0\u{a0}GB · 2 minutes left"
        );
        // Then 1 MB/s for 20 s: the old rate drops out of the window.
        for s in 1..=20 {
            progress.copied(10 + s, 50_000_000 + s * 1_000_000, at(5.0 + s as f64));
        }
        let left = progress.remaining(at(25.0)).unwrap().as_secs_f64();
        assert!((left - 930.0).abs() < 1.0, "{left}");
        // No estimate yet in the first seconds.
        let mut fresh = Progress::default();
        fresh.totals(1, 100, at(0.0));
        fresh.copied(0, 50, at(1.0));
        assert_eq!(fresh.remaining(at(1.0)), None);
    }

    #[test]
    fn items_without_bytes() {
        let mut progress = Progress::default();
        progress.item(2, 8, "c.jpg".into());
        assert_eq!(progress.fraction(), Some(0.25));
        assert_eq!(
            progress.text("Moving to Trash", Instant::now()),
            "Moving to Trash 3 of 8 items…"
        );
        progress.item(0, 1, "Holiday".into());
        assert_eq!(progress.fraction(), None);
        assert_eq!(
            progress.text("Deleting", Instant::now()),
            "Deleting “Holiday”…"
        );
    }
}
