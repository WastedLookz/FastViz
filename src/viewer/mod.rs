//! Fullscreen viewer: one photo or video at a time, shrink-to-fit, GPU zoom
//! and pan, and the neighbors preloaded (decoded and uploaded) so moving
//! between items is instant. Until an item decodes, its grid thumbnail
//! stands in, stretched to the same place. Videos play with mpv over the
//! canvas, which shows their first frame until playback starts. The wheel
//! moves between items; Up/Down zoom. R / L turn and C crops (`tools`).

pub mod camera;
mod canvas;
mod crop;
mod load;
mod playback;
mod slideshow;
mod tools;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gdk, glib, graphene};

use crate::loader::texture_from;
use crate::media::Kind;
use crate::model::FileItem;
use crate::trace;
use canvas::Canvas;
use load::{Loaded, Pool, Request};
use playback::Playback;
use slideshow::Slideshow;
pub use slideshow::SlideshowOptions;
use tools::{Cropping, EditedHandler, Job, MessageHandler, Queue, Tools};

/// Logical pixels at the bottom edge where the wheel zooms.
const BOTTOM_EDGE: f64 = 3.0;

/// Zoom factor per Up/Down press.
const ZOOM_STEP: f64 = 1.25;
/// Pointer travel that turns a click into a drag.
const DRAG_THRESHOLD: f64 = 4.0;
const CURSOR_HIDE: Duration = Duration::from_millis(1500);
/// How long a RAW file stays on screen before its development starts.
const RAW_SETTLE: Duration = Duration::from_millis(300);

/// A decoded image, ready to draw.
#[derive(Clone)]
struct Shown {
    texture: gdk::Texture,
    width: u32,
    height: u32,
    full: bool,
    frames: Option<Rc<Vec<(gdk::Texture, u32)>>>,
    /// Quarter turns clockwise to draw it with (turned before its file is).
    turn: u8,
}

type ItemHandler = Box<dyn Fn(Option<FileItem>)>;
type DeleteHandler = Box<dyn Fn(FileItem)>;
type BackgroundHandler = Box<dyn Fn(bool)>;

pub struct Viewer {
    me: Weak<Self>,
    pub widget: gtk::Overlay,
    canvas: Canvas,
    info: gtk::Label,
    /// The file's metadata (a photo's EXIF, a video's streams and tags),
    /// shown while the pointer is at the right edge.
    details: gtk::ScrolledWindow,
    details_grid: gtk::Grid,
    note: gtk::Label,
    playback: Rc<Playback>,
    pool: Pool,
    model: RefCell<Option<gtk::SelectionModel>>,
    /// Watcher invalidating `media_positions` when the grid model changes.
    model_signal: RefCell<Option<(gtk::SelectionModel, glib::SignalHandlerId)>>,
    /// Sorted model positions of media items, cached for the `I` overlay.
    media_positions: RefCell<Option<Vec<u32>>>,
    current: RefCell<Option<FileItem>>,
    position: Cell<u32>,
    /// Screen size in device pixels, which previews are decoded for.
    screen: Cell<(u32, u32)>,
    /// Decoded current item and neighbors, by item id.
    cache: RefCell<HashMap<u64, Shown>>,
    /// Item whose decoded image (not stand-in) the canvas shows.
    showing: Cell<u64>,
    animation: RefCell<Option<glib::SourceId>>,
    cursor_timer: RefCell<Option<glib::SourceId>>,
    pointer: Cell<(f64, f64)>,
    /// Wheel travel not yet turned into a move (touchpads scroll in pixels).
    wheel_travel: Cell<f64>,
    show_info: Cell<bool>,
    /// Item whose metadata the panel holds, and whether it is up.
    details_for: Cell<u64>,
    details_up: Cell<bool>,
    /// The pointer is over the viewer (it has moved there since opening).
    pointer_in: Cell<bool>,
    /// A RAW item that has stayed on screen a moment, so its development is
    /// worth starting (flicking past RAWs shouldn't tie up the decode threads).
    settled: Cell<u64>,
    settle_timer: RefCell<Option<glib::SourceId>>,
    /// The current item couldn't be decoded.
    failed: Cell<bool>,
    /// When the current item was asked for, until it is drawn (for the trace).
    switched: Cell<Option<Instant>>,
    on_exit: RefCell<Option<ItemHandler>>,
    on_delete: RefCell<Option<DeleteHandler>>,
    on_background: RefCell<Option<BackgroundHandler>>,
    slideshow: RefCell<Option<Slideshow>>,
    slideshow_options: Cell<SlideshowOptions>,
    /// Videos loop (Preferences); a slideshow still plays each once.
    loop_videos: Cell<bool>,
    tools: Tools,
    /// The tool strip at the bottom edge is up.
    tools_up: Cell<bool>,
    cropping: Cell<Cropping>,
    /// File edits waiting, and the one being written.
    edits: RefCell<Queue>,
    running: RefCell<Option<Job>>,
    on_edited: RefCell<Option<EditedHandler>>,
    on_message: RefCell<Option<MessageHandler>>,
}

impl Viewer {
    pub fn new(
        black: bool,
        volume: f64,
        info: bool,
        loop_videos: bool,
        slideshow: SlideshowOptions,
    ) -> Rc<Self> {
        let canvas = Canvas::default();
        canvas.set_black(black);
        let playback = Playback::new(volume, black);
        let show_info = info;
        let info = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(16)
            .margin_top(16)
            .xalign(0.0)
            .css_classes(["fv-info"])
            .visible(false)
            .build();
        let details_grid = gtk::Grid::builder()
            .column_spacing(14)
            .row_spacing(2)
            .css_classes(["fv-info"])
            .build();
        let details = gtk::ScrolledWindow::builder()
            .child(&details_grid)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Center)
            .margin_end(16)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .css_classes(["fv-camera"])
            .visible(false)
            .build();
        let note = gtk::Label::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_bottom(24)
            .css_classes(["fv-info"])
            .visible(false)
            .build();
        let tools = Tools::new(&playback.controls);
        let widget = gtk::Overlay::builder()
            .child(&canvas)
            .focusable(true)
            .build();
        widget.add_overlay(&playback.area);
        widget.add_overlay(&tools.crop_view);
        widget.add_overlay(&info);
        widget.add_overlay(&details);
        widget.add_overlay(&note);
        widget.add_overlay(&playback.controls);
        widget.add_overlay(&tools.strip);
        widget.add_overlay(&tools.crop_bar);

        let viewer = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            widget,
            canvas,
            info,
            details,
            details_grid,
            note,
            playback,
            pool: Pool::new(2),
            model: RefCell::default(),
            model_signal: RefCell::default(),
            media_positions: RefCell::default(),
            current: RefCell::default(),
            position: Cell::new(0),
            screen: Cell::new((1920, 1080)),
            cache: RefCell::default(),
            showing: Cell::new(0),
            animation: RefCell::default(),
            cursor_timer: RefCell::default(),
            pointer: Cell::new((0.0, 0.0)),
            wheel_travel: Cell::new(0.0),
            show_info: Cell::new(show_info),
            details_for: Cell::new(0),
            details_up: Cell::new(false),
            pointer_in: Cell::new(false),
            settled: Cell::new(0),
            settle_timer: RefCell::default(),
            failed: Cell::new(false),
            switched: Cell::new(None),
            on_exit: RefCell::default(),
            on_delete: RefCell::default(),
            on_background: RefCell::default(),
            slideshow: RefCell::default(),
            slideshow_options: Cell::new(slideshow),
            loop_videos: Cell::new(loop_videos),
            tools,
            tools_up: Cell::new(false),
            cropping: Cell::new(Cropping::Off),
            edits: RefCell::default(),
            running: RefCell::default(),
            on_edited: RefCell::default(),
            on_message: RefCell::default(),
        });
        viewer.update_loop();
        viewer.connect_input();
        viewer.connect_tools();
        // A video showing its first frame (or failing) frees the drive for
        // preloading its neighbors.
        let weak = Rc::downgrade(&viewer);
        viewer.playback.connect_ready(move || {
            if let Some(viewer) = weak.upgrade() {
                viewer.update_overlays();
                viewer.request();
                viewer.slideshow_arm();
            }
        });
        let weak = Rc::downgrade(&viewer);
        viewer.playback.connect_ended(move || {
            if let Some(viewer) = weak.upgrade() {
                viewer.slideshow_video_ended();
            }
        });
        let weak = Rc::downgrade(&viewer);
        viewer.playback.connect_wheel(move |notches| {
            if let Some(viewer) = weak.upgrade() {
                viewer.wheel(notches);
            }
        });

        let weak = Rc::downgrade(&viewer);
        let results = viewer.pool.results.clone();
        glib::spawn_future_local(async move {
            while let Ok(loaded) = results.recv().await {
                let Some(viewer) = weak.upgrade() else {
                    return;
                };
                viewer.loaded(loaded);
            }
        });
        viewer
    }

    /// Called with the item last shown when the viewer closes.
    pub fn connect_exit(&self, f: impl Fn(Option<FileItem>) + 'static) {
        self.on_exit.replace(Some(Box::new(f)));
    }

    /// Called to delete an item; the viewer has already moved on from it.
    pub fn connect_delete(&self, f: impl Fn(FileItem) + 'static) {
        self.on_delete.replace(Some(Box::new(f)));
    }

    /// Called when B switches the background (true = black).
    pub fn connect_background(&self, f: impl Fn(bool) + 'static) {
        self.on_background.replace(Some(Box::new(f)));
    }

    /// Called when the video volume changes.
    pub fn connect_volume(&self, f: impl Fn(f64) + 'static) {
        self.playback.connect_volume(f);
    }

    pub fn set_black(&self, black: bool) {
        self.canvas.set_black(black);
        self.playback.set_black(black);
    }

    pub fn set_loop_videos(&self, on: bool) {
        self.loop_videos.set(on);
        self.update_loop();
    }

    /// Loops videos when chosen, except in a slideshow (which moves on at
    /// each video's end).
    fn update_loop(&self) {
        let slideshow = self.slideshow.borrow().is_some();
        self.playback.set_loop(self.loop_videos.get() && !slideshow);
    }

    /// Whether the I info overlay is on (remembered between sessions).
    pub fn info_shown(&self) -> bool {
        self.show_info.get()
    }

    pub fn is_open(&self) -> bool {
        self.current.borrow().is_some()
    }

    /// Leaves fullscreen, as Esc does.
    pub fn close(&self) {
        if self.is_open() {
            self.exit();
        }
    }

    fn set_model(&self, model: Option<&gtk::SelectionModel>) {
        if let Some((old, id)) = self.model_signal.take() {
            old.disconnect(id);
        }
        self.media_positions.replace(None);
        if let Some(model) = model {
            let me = self.me.clone();
            let id = model.connect_items_changed(move |_, _, _, _| {
                if let Some(viewer) = me.upgrade() {
                    viewer.media_positions.replace(None);
                }
            });
            self.model_signal.replace(Some((model.clone(), id)));
        }
        self.model.replace(model.cloned());
    }

    /// Opens the item at `position` of `model`; `screen` is in device pixels.
    pub fn open(&self, model: &gtk::SelectionModel, position: u32, screen: (u32, u32)) {
        self.set_model(Some(model));
        self.screen.set(screen);
        if let Some(item) = model.item(position).and_downcast::<FileItem>() {
            self.show(item, position);
        }
        self.widget.grab_focus();
        // A double-click in the grid hands the focus back to the clicked
        // tile after opening us; take it again once that click is done.
        let widget = self.widget.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(widget) = widget.upgrade().filter(|w| w.is_mapped()) {
                widget.grab_focus();
            }
        });
        self.pointer_moved();
    }

    fn exit(&self) {
        self.end_crop();
        self.hide_tools();
        self.stop_slideshow();
        self.stop_animation();
        self.playback.stop();
        if let Some(timer) = self.cursor_timer.take() {
            timer.remove();
        }
        self.widget.set_cursor(None);
        self.pointer_in.set(false);
        if self.details_up.replace(false) {
            self.details.set_visible(false);
        }
        let item = self.current.take();
        self.set_model(None);
        self.cache.borrow_mut().clear();
        self.pool.request(Vec::new());
        self.canvas.set_image(None, 0, 0);
        self.showing.set(0);
        if let Some(f) = self.on_exit.borrow().as_ref() {
            f(item);
        }
    }

    fn show(&self, item: FileItem, position: u32) {
        self.stop_animation();
        if self.details_up.replace(false) {
            self.details.set_visible(false);
        }
        self.position.set(position);
        self.current.replace(Some(item.clone()));
        if let Some(timer) = self.settle_timer.take() {
            timer.remove();
        }
        self.settled.set(0);
        if crate::media::is_raw(item.entry().format) {
            let me = self.me.clone();
            let id = item.id();
            let timer = glib::timeout_add_local_once(RAW_SETTLE, move || {
                if let Some(viewer) = me.upgrade() {
                    viewer.settle_timer.take();
                    viewer.settled.set(id);
                    viewer.request();
                }
            });
            self.settle_timer.replace(Some(timer));
        }
        self.failed.set(false);
        self.switched.set(Some(Instant::now()));
        let video = item.entry().kind == Kind::Video;
        self.canvas.set_fill(video || self.slideshow_stretches());
        let cached = self.cache.borrow().get(&item.id()).cloned();
        match cached {
            Some(shown) => self.display(item.id(), &shown),
            None => {
                // Stand in with the grid thumbnail, at the real image's size.
                let thumbnail = item.texture();
                let (width, height) = item
                    .meta()
                    .map(|m| (m.width, m.height))
                    .or_else(|| {
                        thumbnail
                            .as_ref()
                            .map(|t| (t.width() as u32, t.height() as u32))
                    })
                    .unwrap_or((0, 0));
                self.canvas.set_image(thumbnail.as_ref(), width, height);
                // Turns not yet in its file (or being written) apply to it too.
                self.canvas.set_turn(self.pending_turns(item.id(), true));
                self.showing.set(0);
            }
        }
        let turns = self.pending_turns(item.id(), true);
        if !video || !self.playback.play(&item.entry().path, turns) {
            self.playback.stop();
        }
        self.update_overlays();
        self.update_edit_actions();
        self.request();
        if !video {
            self.playback.show_controls(false);
        }
        self.slideshow_arm();
        let (x, y) = self.pointer.get();
        self.details_hover(x);
        self.tools_hover(y);
    }

    fn display(&self, id: u64, shown: &Shown) {
        // The crop frame sits on the picture as it is laid out now.
        if self.cropping.get() == Cropping::On
            && self.showing.get() == id
            && !self
                .canvas
                .same_layout(shown.width, shown.height, shown.turn)
        {
            return;
        }
        if self.showing.replace(id) == id {
            self.canvas
                .replace_image(&shown.texture, shown.width, shown.height, shown.turn);
        } else {
            self.canvas
                .set_image(Some(&shown.texture), shown.width, shown.height);
            self.canvas.set_turn(shown.turn);
        }
        // A crop being saved stays framed until the cropped picture is up.
        if self.cropping.get() == Cropping::Saving && self.current_id() == Some(id) {
            self.end_crop();
        }
        if let Some(frames) = &shown.frames {
            self.animate(frames.clone(), 0);
        }
        if let Some(started) = self.switched.take() {
            trace!(
                "fullscreen: drawn {:.1} ms after switching{}",
                started.elapsed().as_secs_f64() * 1e3,
                if shown.full { "" } else { " (preview)" }
            );
        }
        self.update_overlays();
    }

    /// Asks for the current item (and full detail if zoomed past the
    /// preview), then the next and previous ones; drops other decoded items.
    /// A playing video needs no still, and its neighbors wait until it shows
    /// a frame, leaving the drive to mpv.
    fn request(&self) {
        let Some(current) = self.current.borrow().clone() else {
            return;
        };
        let mut wanted = vec![(current.clone(), 0)];
        if let Some((_, next)) = self.neighbor(1) {
            wanted.push((next, 1));
        }
        if let Some((_, previous)) = self.neighbor(-1) {
            wanted.push((previous, 2));
        }
        self.cache
            .borrow_mut()
            .retain(|id, _| wanted.iter().any(|(item, _)| item.id() == *id));

        let screen = Some(self.screen.get());
        let request = |item: &FileItem, screen, priority| {
            let entry = item.entry();
            Request {
                id: item.id(),
                path: entry.path.clone(),
                kind: entry.kind,
                format: entry.format,
                screen,
                priority,
            }
        };
        let playing = self.playback.is_active();
        let starting = playing && !self.playback.is_ready();
        let mut requests = Vec::new();
        let cache = self.cache.borrow();
        for (item, priority) in &wanted {
            let skip = if item.id() == current.id() {
                playing
            } else {
                starting
            };
            if !skip && !cache.contains_key(&item.id()) {
                requests.push(request(item, screen, *priority));
            }
        }
        let current_full = cache.get(&current.id()).is_some_and(|s| s.full);
        // A RAW file's real development follows its embedded preview once
        // the file has stayed on screen a moment.
        let raw = self.settled.get() == current.id();
        let detail = raw || (self.canvas.is_zoomed() && self.canvas.needs_more_detail());
        if !current_full && detail && cache.contains_key(&current.id()) {
            requests.push(request(&current, None, 0));
        }
        drop(cache);
        self.pool.request(requests);
    }

    fn loaded(&self, loaded: Loaded) {
        let id = match &loaded {
            Loaded::Still { id, .. } | Loaded::Animation { id, .. } | Loaded::Failed { id, .. } => {
                *id
            }
        };
        // Decoded while its file was being rewritten: it may be either version.
        if self.being_edited(id) {
            return;
        }
        let turn = self.pending_turns(id, false);
        let (id, shown) = match loaded {
            Loaded::Still {
                id,
                pixels,
                width,
                height,
                full,
            } => {
                let (texture, _) = texture_from(pixels);
                let shown = Shown {
                    texture,
                    width,
                    height,
                    full,
                    frames: None,
                    turn,
                };
                (id, shown)
            }
            Loaded::Animation { id, frames } => {
                let (width, height) = frames[0].0.dimensions();
                let frames: Vec<(gdk::Texture, u32)> = frames
                    .into_iter()
                    .map(|(frame, delay)| {
                        (texture_from(crate::decode::Pixels::Rgba(frame)).0, delay)
                    })
                    .collect();
                let shown = Shown {
                    texture: frames[0].0.clone(),
                    width,
                    height,
                    full: true,
                    frames: Some(Rc::new(frames)),
                    turn,
                };
                (id, shown)
            }
            Loaded::Failed { id, full } => {
                if !full && self.current_id() == Some(id) {
                    self.canvas.set_image(None, 0, 0);
                    self.failed.set(true);
                    self.end_crop();
                    self.update_overlays();
                    self.update_edit_actions();
                }
                return;
            }
        };
        let current = self.current_id() == Some(id);
        let wanted = current
            || [1, -1]
                .iter()
                .any(|&step| self.neighbor(step).is_some_and(|(_, item)| item.id() == id));
        if !wanted {
            return;
        }
        // Keep the best version: a late preview never replaces a full image.
        let better = self
            .cache
            .borrow()
            .get(&id)
            .is_none_or(|old| shown.full || !old.full);
        if !better {
            return;
        }
        let refined = shown.full && self.showing.get() == id;
        self.cache.borrow_mut().insert(id, shown.clone());
        if current {
            if refined {
                trace!(
                    "fullscreen: full resolution {} × {} shown",
                    shown.width, shown.height
                );
            }
            self.display(id, &shown);
            // A settled RAW file's embedded preview is up: develop the real image.
            if !shown.full && self.settled.get() == id {
                self.request();
            }
        } else {
            self.preupload(&shown.texture);
        }
    }

    /// Uploads a texture now (drawing it once, 1 px, offscreen), so showing
    /// it later doesn't wait for the GPU copy.
    fn preupload(&self, texture: &gdk::Texture) {
        let Some(renderer) = self.widget.native().and_then(|n| n.renderer()) else {
            return;
        };
        let snapshot = gtk::Snapshot::new();
        let pixel = graphene::Rect::new(0.0, 0.0, 1.0, 1.0);
        snapshot.append_texture(texture, &pixel);
        if let Some(node) = snapshot.to_node() {
            let _ = renderer.render_texture(node, Some(&pixel));
        }
    }

    fn animate(&self, frames: Rc<Vec<(gdk::Texture, u32)>>, index: usize) {
        let (texture, delay) = &frames[index];
        self.canvas.replace_texture(texture);
        let me = self.me.clone();
        let next = (index + 1) % frames.len();
        let id =
            glib::timeout_add_local_once(Duration::from_millis(u64::from(*delay)), move || {
                if let Some(viewer) = me.upgrade() {
                    viewer.animation.take();
                    viewer.animate(frames.clone(), next);
                }
            });
        if let Some(old) = self.animation.replace(Some(id)) {
            old.remove();
        }
    }

    fn stop_animation(&self) {
        if let Some(id) = self.animation.take() {
            id.remove();
        }
    }

    fn current_id(&self) -> Option<u64> {
        self.current.borrow().as_ref().map(FileItem::id)
    }

    /// The current item's position, found again if the grid changed.
    fn locate(&self) -> Option<u32> {
        let model = self.model.borrow().clone()?;
        let current = self.current.borrow().clone()?;
        let position = self.position.get();
        if model.item(position).as_ref() == Some(current.upcast_ref()) {
            return Some(position);
        }
        let found = self.position_of(&current)?;
        self.position.set(found);
        Some(found)
    }

    /// The nearest photo or video `step` (+1 or -1) away from the current
    /// one, in slideshow order while one runs.
    fn neighbor(&self, step: i64) -> Option<(u32, FileItem)> {
        if self.slideshow.borrow().is_some() {
            return self.slideshow_neighbor(step);
        }
        match self.locate() {
            Some(start) => self.media_from(i64::from(start) + step, step),
            // It left the grid (another app deleted it): its neighbors are
            // around where it was.
            None if self.current.borrow().is_some() => {
                let gap = i64::from(self.position.get());
                self.media_from(if step > 0 { gap } else { gap - 1 }, step)
            }
            None => None,
        }
    }

    /// Another app changed `old`'s file and the grid has `new` in its place:
    /// if it is on screen, the new version is decoded (the old one stays up
    /// until then).
    pub fn item_replaced(&self, old: &FileItem, new: &FileItem) {
        if !self.is_open() {
            return;
        }
        self.slideshow_replace(old, new);
        self.cache.borrow_mut().remove(&old.id());
        if self.details_for.get() == old.id() {
            self.details_for.set(0);
        }
        if self.current.borrow().as_ref() == Some(old) {
            self.current.replace(Some(new.clone()));
            self.locate();
            self.update_overlays();
            self.request();
        }
    }

    /// Where `item` is in the grid now.
    fn position_of(&self, item: &FileItem) -> Option<u32> {
        let model = self.model.borrow().clone()?;
        (0..model.n_items()).find(|&p| model.item(p).as_ref() == Some(item.upcast_ref()))
    }

    /// The first photo or video at or after `position`, moving by `step`.
    fn media_from(&self, mut position: i64, step: i64) -> Option<(u32, FileItem)> {
        let model = self.model.borrow().clone()?;
        while position >= 0 && position < i64::from(model.n_items()) {
            if let Some(item) = model.item(position as u32).and_downcast::<FileItem>()
                && item.entry().kind.is_media()
            {
                return Some((position as u32, item));
            }
            position += step;
        }
        None
    }

    fn go(&self, target: Option<(u32, FileItem)>) {
        if let Some((position, item)) = target {
            self.show(item, position);
        }
    }

    fn delete_current(&self) {
        let Some(item) = self.current.borrow().clone() else {
            return;
        };
        match self.neighbor(1).or_else(|| self.neighbor(-1)) {
            Some((position, next)) => self.show(next, position),
            None => self.exit(),
        }
        if let Some(f) = self.on_delete.borrow().as_ref() {
            f(item);
        }
    }

    fn toggle_background(&self) {
        let black = !self.canvas.is_black();
        self.canvas.set_black(black);
        self.playback.set_black(black);
        if let Some(f) = self.on_background.borrow().as_ref() {
            f(black);
        }
    }

    fn update_overlays(&self) {
        let Some(item) = self.current.borrow().clone() else {
            return;
        };
        let entry = item.entry();
        let video = entry.kind == Kind::Video;
        let note = if self.failed.get() {
            Some("Can't open this file")
        } else if video && self.playback.failed() {
            Some("Can't play this video")
        } else if video && self.playback.unavailable() {
            Some("Video playback isn't available (mpv didn't start)")
        } else if self.slideshow_paused() {
            Some("Slideshow paused")
        } else {
            None
        };
        self.note.set_text(note.unwrap_or_default());
        self.note.set_visible(note.is_some());
        if !self.show_info.get() {
            self.info.set_visible(false);
            return;
        }
        let date = glib::DateTime::from_unix_local(item.date_taken())
            .and_then(|d| d.format("%Y-%m-%d %H:%M"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let size = self
            .cache
            .borrow()
            .get(&item.id())
            .map(|s| {
                if s.turn % 2 == 1 {
                    (s.height, s.width)
                } else {
                    (s.width, s.height)
                }
            })
            .or_else(|| item.meta().map(|m| (m.width, m.height)));
        let mut details = vec![date, item.format().to_owned()];
        if let Some((width, height)) = size {
            details.push(format!("{width} × {height}"));
        }
        details.push(glib::format_size(entry.size).to_string());
        let (index, total) = self.media_index();
        let text = format!(
            "{}\n{}\n{index} of {total}",
            glib::markup_escape_text(&entry.name),
            details.join("  ·  ")
        );
        self.info.set_markup(&text);
        self.info.set_visible(true);
    }

    /// The current item's number among the folder's photos and videos, and their count.
    fn media_index(&self) -> (u32, u32) {
        let (Some(model), Some(position)) = (self.model.borrow().clone(), self.locate()) else {
            return (0, 0);
        };
        let mut cache = self.media_positions.borrow_mut();
        let positions = cache.get_or_insert_with(|| {
            (0..model.n_items())
                .filter(|&p| {
                    model
                        .item(p)
                        .and_downcast::<FileItem>()
                        .is_some_and(|item| item.entry().kind.is_media())
                })
                .collect()
        });
        let total = positions.len() as u32;
        let index = match positions.binary_search(&position) {
            Ok(i) => i as u32 + 1,
            Err(i) => i as u32,
        };
        (index, total)
    }

    /// Shows the pointer (and a video's controls), and hides them again
    /// after a moment of stillness away from the controls.
    fn pointer_moved(&self) {
        self.widget.set_cursor(None);
        if let Some(timer) = self.cursor_timer.take() {
            timer.remove();
        }
        // The pointer stays while cropping.
        if self.cropping() {
            return;
        }
        self.playback.show_controls(true);
        let me = self.me.clone();
        let timer = glib::timeout_add_local_once(CURSOR_HIDE, move || {
            if let Some(viewer) = me.upgrade() {
                viewer.cursor_timer.take();
                if viewer.playback.controls_hovered() || viewer.tools_hovered() {
                    viewer.pointer_moved();
                    return;
                }
                viewer.widget.set_cursor_from_name(Some("none"));
                viewer.playback.show_controls(false);
            }
        });
        self.cursor_timer.replace(Some(timer));
    }

    /// Pushing the pointer against the right edge brings up the file's
    /// metadata (a photo's EXIF, a video's container, streams and tags);
    /// moving left of the panel puts it away.
    fn details_hover(&self, x: f64) {
        let width = f64::from(self.widget.width());
        // Only a pointer that is really over the viewer (and a viewer that
        // has its size): just after opening, the width can still be 0 and
        // the last pointer position stale, which made the panel pop up.
        if !self.pointer_in.get() || width <= 0.0 {
            if self.details_up.replace(false) {
                self.details.set_visible(false);
            }
            return;
        }
        let edge = if self.details_up.get() {
            width - f64::from(self.details.width()) - 32.0
        } else {
            width - 6.0
        };
        let want = x >= edge && !self.cropping() && self.current.borrow().is_some();
        if want == self.details_up.get() {
            return;
        }
        self.details_up.set(want);
        if !want {
            self.details.set_visible(false);
            return;
        }
        let Some(item) = self.current.borrow().clone() else {
            return;
        };
        if self.details_for.get() == item.id() {
            self.details.set_visible(true);
            return;
        }
        let path = item.entry().path.clone();
        let video = item.entry().kind == Kind::Video;
        let me = self.me.clone();
        glib::spawn_future_local(async move {
            // Photos: one untitled list. Videos: File, Video, Audio, ...
            let sections: Vec<crate::video::Section> = gtk::gio::spawn_blocking(move || {
                if video {
                    crate::video::details(&path)
                } else {
                    vec![(String::new(), camera::read(&path))]
                }
            })
            .await
            .unwrap_or_default();
            let Some(viewer) = me.upgrade() else {
                return;
            };
            // The item may have changed meanwhile.
            if viewer.current.borrow().as_ref().map(FileItem::id) != Some(item.id()) {
                return;
            }
            while let Some(child) = viewer.details_grid.first_child() {
                viewer.details_grid.remove(&child);
            }
            let cell = |text: &str, column: i32, row: i32, dim: bool| {
                let label = gtk::Label::builder()
                    .label(text)
                    .xalign(0.0)
                    .yalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .max_width_chars(if dim { 22 } else { 40 })
                    .build();
                if dim {
                    label.set_opacity(0.6);
                }
                viewer.details_grid.attach(&label, column, row, 1, 1);
            };
            let mut row = 0;
            for (title, rows) in sections.iter().filter(|(_, rows)| !rows.is_empty()) {
                if !title.is_empty() {
                    let heading = gtk::Label::builder()
                        .label(title)
                        .xalign(0.0)
                        .css_classes(["heading"])
                        .margin_top(if row > 0 { 10 } else { 0 })
                        .margin_bottom(2)
                        .build();
                    viewer.details_grid.attach(&heading, 0, row, 2, 1);
                    row += 1;
                }
                for (name, value) in rows {
                    cell(name, 0, row, true);
                    cell(value, 1, row, false);
                    row += 1;
                }
            }
            if row == 0 {
                cell("No metadata in this file", 0, 0, false);
            }
            let room = (viewer.widget.height() - 64).max(120);
            viewer.details.set_max_content_height(room);
            viewer.details_for.set(item.id());
            viewer.details.set_visible(viewer.details_up.get());
        });
    }

    fn video_current(&self) -> bool {
        self.current
            .borrow()
            .as_ref()
            .is_some_and(|item| item.entry().kind == Kind::Video)
    }

    /// Handles a key without Ctrl or Alt; false if it isn't ours.
    fn key_pressed(&self, key: gdk::Key) -> bool {
        use gdk::Key;
        if self.cropping() {
            self.crop_key(key);
            return true;
        }
        match key {
            Key::Escape => self.exit(),
            Key::Right | Key::Page_Down | Key::KP_Page_Down => self.go(self.neighbor(1)),
            Key::Left | Key::Page_Up | Key::KP_Page_Up | Key::BackSpace => {
                self.go(self.neighbor(-1))
            }
            Key::Home | Key::KP_Home => self.go(self.media_from(0, 1)),
            Key::End | Key::KP_End => {
                let last = self.model.borrow().as_ref().map_or(0, |m| m.n_items());
                self.go(self.media_from(i64::from(last) - 1, -1));
            }
            Key::_0 | Key::KP_0 => self.canvas.fit(),
            Key::b | Key::B => self.toggle_background(),
            Key::i | Key::I => {
                self.show_info.set(!self.show_info.get());
                self.update_overlays();
            }
            Key::Up | Key::KP_Up => self.zoom_or_volume(1.0),
            Key::Down | Key::KP_Down => self.zoom_or_volume(-1.0),
            Key::Delete | Key::KP_Delete => self.delete_current(),
            Key::space if self.slideshow.borrow().is_some() => self.toggle_slideshow_pause(),
            Key::space if self.video_current() => self.playback.toggle_pause(),
            Key::m | Key::M if self.video_current() => self.playback.toggle_mute(),
            Key::r | Key::R => self.rotate(1),
            Key::l | Key::L => self.rotate(3),
            Key::c | Key::C => self.start_crop(),
            _ => return false,
        }
        true
    }

    /// The wheel moves between items, one per notch (down = next).
    fn wheel(&self, notches: f64) {
        let mut travel = self.wheel_travel.get();
        if travel * notches < 0.0 {
            travel = 0.0;
        }
        travel += notches;
        while travel >= 1.0 {
            self.go(self.neighbor(1));
            travel -= 1.0;
        }
        while travel <= -1.0 {
            self.go(self.neighbor(-1));
            travel += 1.0;
        }
        self.wheel_travel.set(travel);
    }

    /// The pointer is at the very bottom edge of a photo, where the wheel
    /// zooms, or on the tool strip (which has the zoom).
    fn pointer_in_zoom_strip(&self) -> bool {
        if self.video_current() || !self.pointer_in.get() {
            return false;
        }
        if self.tools_hovered() {
            return true;
        }
        let height = f64::from(self.widget.height());
        self.pointer.get().1 >= height - BOTTOM_EDGE
    }

    /// Zooms `steps` steps (positive = in) around the middle of the screen,
    /// for Up/Down and the wheel at the bottom edge alike.
    fn zoom_steps(&self, steps: f64) {
        let (x, y) = (
            f64::from(self.widget.width()) / 2.0,
            f64::from(self.widget.height()) / 2.0,
        );
        self.canvas.zoom_at(ZOOM_STEP.powf(steps), x, y);
        self.request();
    }

    /// Up/Down: zoom, or a video's volume.
    fn zoom_or_volume(&self, steps: f64) {
        if self.video_current() {
            self.playback.step_volume(steps);
            self.pointer_moved();
            return;
        }
        self.zoom_steps(steps);
    }

    /// A click without movement toggles 100%, or pauses a video; during a
    /// slideshow it stops the slideshow.
    fn clicked(&self, x: f64, y: f64) {
        // The second click of a double-click ends after we've left.
        if !self.is_open() || self.cropping() || self.on_bars(x, y) {
            return;
        }
        if self.slideshow.borrow().is_some() {
            self.stop_slideshow();
        } else if !self.video_current() {
            self.canvas.toggle_actual_size(x, y);
            self.request();
        } else {
            self.playback.toggle_pause();
        }
    }

    fn connect_input(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, modifiers| {
                let plain = !modifiers
                    .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if plain && viewer.key_pressed(key) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        ));
        self.widget.add_controller(keys);

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            move |_, x, y| {
                if viewer.pointer.replace((x, y)) != (x, y) {
                    viewer.pointer_moved();
                }
                viewer.pointer_in.set(true);
                viewer.details_hover(x);
                viewer.tools_hover(y);
            }
        ));
        motion.connect_leave(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            move |_| {
                viewer.pointer_in.set(false);
                viewer.details_hover(0.0);
                viewer.tools_hover(0.0);
            }
        ));
        self.widget.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.connect_scroll(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |controller, _, dy| {
                let notches = playback::notches(controller, dy);
                if viewer.cropping() {
                    return glib::Propagation::Stop;
                }
                if viewer.pointer_in_zoom_strip() {
                    viewer.zoom_steps(-notches);
                } else {
                    viewer.wheel(notches);
                }
                glib::Propagation::Stop
            }
        ));
        self.widget.add_controller(scroll);

        // Drag pans when zoomed.
        let drag = gtk::GestureDrag::new();
        let last = Rc::new(Cell::new((0.0, 0.0)));
        drag.connect_drag_begin(glib::clone!(
            #[strong]
            last,
            move |_, _, _| last.set((0.0, 0.0))
        ));
        drag.connect_drag_update(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            #[strong]
            last,
            move |_, dx, dy| {
                let (lx, ly) = last.replace((dx, dy));
                viewer.canvas.pan(dx - lx, dy - ly);
            }
        ));
        drag.connect_drag_end(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            move |drag, dx, dy| {
                if dx.hypot(dy) < DRAG_THRESHOLD
                    && let Some((x, y)) = drag.start_point()
                {
                    viewer.clicked(x, y);
                }
            }
        ));
        self.widget.add_controller(drag);

        // Mouse back/forward buttons; a double-click leaves fullscreen. Any
        // click also takes the keyboard focus back if something took it.
        let buttons = gtk::GestureClick::builder().button(0).build();
        buttons.connect_pressed(glib::clone!(
            #[weak(rename_to = viewer)]
            self,
            move |gesture, presses, x, y| {
                viewer.widget.grab_focus();
                if viewer.cropping() {
                    return;
                }
                match gesture.current_button() {
                    gdk::BUTTON_PRIMARY if presses == 2 && !viewer.on_bars(x, y) => viewer.exit(),
                    gdk::BUTTON_SECONDARY if presses == 1 => viewer.context_menu(x, y),
                    8 => viewer.go(viewer.neighbor(-1)),
                    9 => viewer.go(viewer.neighbor(1)),
                    _ => {}
                }
            }
        ));
        self.widget.add_controller(buttons);
    }
}
